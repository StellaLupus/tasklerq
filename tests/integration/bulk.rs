//! Интеграционные тесты репозитория массовых операций (`bulk::apply`, `bulk::undo`).

use crate::support;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tasklerq::domain::bulk::{
    BulkDuePreset, BulkOperation, BulkReschedule, BulkSkipReason, BulkSkipped, BulkTarget,
    MAX_BULK_ITEMS,
};
use tasklerq::domain::error::DomainError;
use tasklerq::domain::models::{
    Actor, ActorType, ItemPatch, ItemStatus, ListKind, RecurrenceFreq, RecurrenceInput,
};
use tasklerq::domain::search::{AssigneeFilter, FilterSpec, SavedViewScope};
use tasklerq::http::router::{AppState, build_router};
use tasklerq::security_audit::Audit;
use tasklerq::storage::repositories::{bulk, items, lists, members, saved_views};
use tower::ServiceExt;
use uuid::Uuid;

fn app_at(pool: &PgPool, now: DateTime<Utc>) -> Router {
    let state =
        AppState::new(pool.clone(), Audit::new(pool.clone())).with_clock(Arc::new(move || now));
    build_router(state)
}

async fn send_raw(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: impl Into<Body>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    if let Some(ct) = content_type {
        builder = builder.header("content-type", ct);
    }
    let req = builder.body(body.into()).expect("request");
    let resp = app.clone().oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, json)
}

#[tokio::test]
async fn bulk_apply_move_list_assign_complete_and_delete_partial_apply() {
    let db = support::db().await;
    let hh = support::create_household(&db.pool).await;
    let now = support::utc(2026, 12, 20, 9, 0);
    let owner = hh.owner();
    let member = hh.member();

    let mut conn = db.pool.acquire().await.expect("conn");
    let tasks2 = lists::create(&mut conn, hh.household_id, ListKind::Tasks, "Работа", now)
        .await
        .expect("second tasks list");
    let archived_tasks = lists::create(&mut conn, hh.household_id, ListKind::Tasks, "Архив", now)
        .await
        .expect("archived list");

    let task_open = support::create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "Открытая задача"),
    )
    .await;
    let task_in_target = support::create_item(
        &db.pool,
        &hh,
        tasks2.id,
        &owner,
        support::new_item(tasks2.id, "Уже в целевом"),
    )
    .await;
    let task_in_archived = support::create_item(
        &db.pool,
        &hh,
        archived_tasks.id,
        &owner,
        support::new_item(archived_tasks.id, "В архивном"),
    )
    .await;
    lists::update(
        &mut conn,
        hh.household_id,
        archived_tasks.id,
        None,
        Some(true),
        true,
        now,
    )
    .await
    .expect("archive list");

    let shop_item = support::create_item(
        &db.pool,
        &hh,
        hh.shopping_list_id,
        &owner,
        support::new_item(hh.shopping_list_id, "Молоко"),
    )
    .await;

    let mut event_input = support::new_item(hh.events_list_id, "Встреча");
    event_input.due_at = Some(support::utc(2026, 12, 21, 11, 0));
    event_input.end_at = Some(support::utc(2026, 12, 21, 12, 0));
    let event_item =
        support::create_item(&db.pool, &hh, hh.events_list_id, &owner, event_input).await;

    // 1. MoveList: task_open -> tasks2; shop_item -> WrongKind; task_in_target -> Unchanged; task_in_archived -> NotFound.
    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![
            task_open.id,
            shop_item.id,
            task_in_target.id,
            task_in_archived.id,
        ]),
        Some(hh.owner_id),
        &BulkOperation::MoveList { list_id: tasks2.id },
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("move_list apply");
    assert!(res.bulk_operation_id.is_some());
    assert_eq!(res.applied_ids, vec![task_open.id]);
    assert!(res.skipped.contains(&BulkSkipped {
        item_id: shop_item.id,
        reason: BulkSkipReason::WrongKind,
    }));
    assert!(res.skipped.contains(&BulkSkipped {
        item_id: task_in_target.id,
        reason: BulkSkipReason::Unchanged,
    }));
    assert!(res.skipped.contains(&BulkSkipped {
        item_id: task_in_archived.id,
        reason: BulkSkipReason::NotFound,
    }));

    // 2. Complete: task_open -> Done; event_item -> UnsupportedForEvents.
    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![task_open.id, event_item.id]),
        None,
        &BulkOperation::Complete,
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete apply");
    assert_eq!(res.applied_ids, vec![task_open.id]);
    assert_eq!(
        res.skipped,
        vec![BulkSkipped {
            item_id: event_item.id,
            reason: BulkSkipReason::UnsupportedForEvents,
        }]
    );

    // 3. Assign: task_in_target -> member (batched_assignment = true); task_open -> AlreadyDone; shop_item -> UnsupportedForKind.
    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![task_in_target.id, task_open.id, shop_item.id]),
        None,
        &BulkOperation::Assign {
            assignee_user_id: Some(hh.member_id),
        },
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("assign apply");
    assert_eq!(res.applied_ids, vec![task_in_target.id]);
    assert!(res.skipped.contains(&BulkSkipped {
        item_id: task_open.id,
        reason: BulkSkipReason::AlreadyDone,
    }));
    assert!(res.skipped.contains(&BulkSkipped {
        item_id: shop_item.id,
        reason: BulkSkipReason::UnsupportedForKind,
    }));
    let batched_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_deliveries
         WHERE household_id = $1 AND item_id = $2 AND batched = true",
    )
    .bind(hh.household_id)
    .bind(task_in_target.id)
    .fetch_one(&mut *conn)
    .await
    .expect("batched delivery count");
    assert_eq!(batched_count, 1);

    // 4. Delete by member: own + system item deleted, owner's item -> Forbidden.
    let member_item = support::create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &member,
        support::new_item(hh.tasks_list_id, "Задача участника"),
    )
    .await;
    let system_item = support::create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &Actor::system(ActorType::System),
        support::new_item(hh.tasks_list_id, "Системная задача"),
    )
    .await;

    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &member,
        &BulkTarget::ItemIds(vec![member_item.id, system_item.id, task_in_target.id]),
        Some(hh.member_id),
        &BulkOperation::Delete,
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("delete apply");
    assert_eq!(res.applied_count, 2);
    assert!(res.applied_ids.contains(&member_item.id));
    assert!(res.applied_ids.contains(&system_item.id));
    assert_eq!(
        res.skipped,
        vec![BulkSkipped {
            item_id: task_in_target.id,
            reason: BulkSkipReason::Forbidden,
        }]
    );
}

#[tokio::test]
async fn bulk_apply_reschedule_presets_clear_and_explicit() {
    let db = support::db().await;
    let hh = support::create_household(&db.pool).await;
    // 2026-12-20 12:00 MSK = 09:00 UTC.
    let now = support::utc(2026, 12, 20, 9, 0);
    let owner = hh.owner();

    // Повторяющаяся задача со временем 14:00 MSK (11:00 UTC) и якорем 2026-12-22 (вторник).
    let rec_due = support::utc(2026, 12, 22, 11, 0);
    let mut rec_input = support::new_item(hh.tasks_list_id, "Еженедельная");
    rec_input.due_at = Some(rec_due);
    rec_input.recurrence = Some(RecurrenceInput {
        freq: RecurrenceFreq::Weekly,
        interval: Some(1),
        byweekday: vec![2],
        until: None,
        timezone: None,
        anchor_date: None,
        month_rule: None,
    });
    let recurring = support::create_item(&db.pool, &hh, hh.tasks_list_id, &owner, rec_input).await;
    let original_anchor = recurring.recurrence.as_ref().unwrap().anchor_date;

    // Будущая вседневная задача (через 10 дней от now).
    let mut future_input = support::new_item(hh.tasks_list_id, "Будущая");
    future_input.due_date = Some(NaiveDate::from_ymd_opt(2026, 12, 30).unwrap());
    let future_task =
        support::create_item(&db.pool, &hh, hh.tasks_list_id, &owner, future_input).await;

    // Событие с end_at (19:00..21:00 MSK = 16:00..18:00 UTC).
    let mut ev_input = support::new_item(hh.events_list_id, "Концерт");
    ev_input.due_at = Some(support::utc(2026, 12, 21, 16, 0));
    ev_input.end_at = Some(support::utc(2026, 12, 21, 18, 0));
    let event = support::create_item(&db.pool, &hh, hh.events_list_id, &owner, ev_input).await;

    let mut conn = db.pool.acquire().await.expect("conn");

    // NextWeek: recurring -> +7 от 2026-12-22 = 2026-12-29 14:00 MSK (11:00 UTC), anchor_date сохранён;
    // future_task -> +7 от 2026-12-30 = 2027-01-06;
    // event -> +7 от 2026-12-21 = 2026-12-28 19:00..21:00 MSK (16:00..18:00 UTC).
    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![recurring.id, future_task.id, event.id]),
        Some(hh.owner_id),
        &BulkOperation::Reschedule(BulkReschedule::Preset(BulkDuePreset::NextWeek)),
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule next_week");
    assert_eq!(res.applied_count, 3);
    assert!(res.skipped.is_empty());

    let updated_rec = items::get(&mut conn, hh.household_id, recurring.id)
        .await
        .expect("reload recurring");
    assert_eq!(updated_rec.due_at, Some(support::utc(2026, 12, 29, 11, 0)));
    assert_eq!(
        updated_rec.recurrence.as_ref().unwrap().anchor_date,
        original_anchor
    );

    let updated_future = items::get(&mut conn, hh.household_id, future_task.id)
        .await
        .expect("reload future");
    assert_eq!(
        updated_future.due_date,
        Some(NaiveDate::from_ymd_opt(2027, 1, 6).unwrap())
    );

    let updated_event = items::get(&mut conn, hh.household_id, event.id)
        .await
        .expect("reload event");
    assert_eq!(
        updated_event.end_at,
        Some(support::utc(2026, 12, 28, 18, 0))
    );

    // Clear: очищает timed- и all-day-задачи, пропускает recurring и event.
    let mut timed_input = support::new_item(hh.tasks_list_id, "Со временем");
    timed_input.due_at = Some(support::utc(2026, 12, 22, 10, 0));
    let timed_task =
        support::create_item(&db.pool, &hh, hh.tasks_list_id, &owner, timed_input).await;

    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![timed_task.id, future_task.id, recurring.id, event.id]),
        None,
        &BulkOperation::Reschedule(BulkReschedule::Preset(BulkDuePreset::Clear)),
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule clear");
    assert_eq!(res.applied_count, 2);
    assert!(res.skipped.contains(&BulkSkipped {
        item_id: recurring.id,
        reason: BulkSkipReason::UnsupportedForRecurrence,
    }));
    assert!(res.skipped.contains(&BulkSkipped {
        item_id: event.id,
        reason: BulkSkipReason::UnsupportedForEvents,
    }));

    let cleared_timed = items::get(&mut conn, hh.household_id, timed_task.id)
        .await
        .unwrap();
    assert!(cleared_timed.due_at.is_none() && cleared_timed.due_date.is_none());
    let cleared_all_day = items::get(&mut conn, hh.household_id, future_task.id)
        .await
        .unwrap();
    assert!(cleared_all_day.due_at.is_none() && cleared_all_day.due_date.is_none());

    // Явная DueDate на timed-событии -> IncompatibleDueKind; на задаче -> ставится due_date.
    let target_date = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![event.id, timed_task.id]),
        None,
        &BulkOperation::Reschedule(BulkReschedule::DueDate(target_date)),
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule due_date");
    assert_eq!(res.applied_ids, vec![timed_task.id]);
    assert_eq!(
        res.skipped,
        vec![BulkSkipped {
            item_id: event.id,
            reason: BulkSkipReason::IncompatibleDueKind,
        }]
    );
}

#[tokio::test]
async fn bulk_apply_dry_run_and_zero_applied_do_not_write_bulk_operations() {
    let db = support::db().await;
    let hh = support::create_household(&db.pool).await;
    let now = support::utc(2026, 12, 20, 9, 0);
    let owner = hh.owner();

    let task = support::create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "Проверить dry_run"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("conn");

    let dry = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![task.id]),
        None,
        &BulkOperation::Complete,
        true,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("dry_run apply");
    assert_eq!(dry.bulk_operation_id, None);
    assert_eq!(dry.applied_ids, vec![task.id]);

    let still_open = items::get(&mut conn, hh.household_id, task.id)
        .await
        .unwrap();
    assert_eq!(still_open.status, ItemStatus::Open);

    // При applied_count == 0 запись в bulk_operations не создаётся.
    let zero = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![task.id]),
        None,
        &BulkOperation::MoveList {
            list_id: hh.tasks_list_id,
        },
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("zero applied");
    assert_eq!(zero.bulk_operation_id, None);
    assert_eq!(zero.applied_count, 0);
    assert_eq!(
        zero.skipped,
        vec![BulkSkipped {
            item_id: task.id,
            reason: BulkSkipReason::Unchanged,
        }]
    );

    let op_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM bulk_operations WHERE household_id = $1")
            .bind(hh.household_id)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    assert_eq!(op_rows, 0);
}

#[tokio::test]
async fn bulk_apply_global_validation_and_view_order() {
    let db = support::db().await;
    let hh = support::create_household(&db.pool).await;
    let now = support::utc(2026, 12, 20, 9, 0);
    let owner = hh.owner();
    let mut conn = db.pool.acquire().await.expect("conn");

    // Пустой и >100 item_ids -> Validation.
    let err = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![]),
        None,
        &BulkOperation::Delete,
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("empty ids");
    assert!(matches!(err, DomainError::Validation(_)));

    let err = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![Uuid::now_v7(); MAX_BULK_ITEMS + 1]),
        None,
        &BulkOperation::Delete,
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("over 100 ids");
    assert!(matches!(err, DomainError::Validation(_)));

    // Неактивный user_id -> Validation.
    let err = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::Filter {
            filter: FilterSpec::default(),
            user_id: Some(Uuid::now_v7()),
        },
        None,
        &BulkOperation::Delete,
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("foreign user_id");
    assert!(matches!(err, DomainError::Validation(_)));

    // Архивный целевой список -> Validation.
    let archived = lists::create(&mut conn, hh.household_id, ListKind::Tasks, "Архив", now)
        .await
        .unwrap();
    lists::update(
        &mut conn,
        hh.household_id,
        archived.id,
        None,
        Some(true),
        true,
        now,
    )
    .await
    .unwrap();
    let err = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![Uuid::now_v7()]),
        None,
        &BulkOperation::MoveList {
            list_id: archived.id,
        },
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("archived target list");
    assert!(matches!(err, DomainError::Validation(_)));

    // Чужой personal view с assignee = Mine и user_id = None -> 404 NotFound ДО mine 422!
    let personal_mine = saved_views::create(
        &mut conn,
        hh.household_id,
        SavedViewScope::Personal,
        Some(hh.owner_id),
        "Мои личные",
        FilterSpec {
            assignee: AssigneeFilter::Mine,
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("create personal view");

    let err = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::View {
            view_id: personal_mine.id,
            user_id: None,
        },
        None,
        &BulkOperation::Delete,
        true,
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("personal view without owner must be NotFound");
    assert!(matches!(err, DomainError::NotFound));

    // Семейный вид с assignee = Mine без user_id -> Validation (422).
    let hh_mine = saved_views::create(
        &mut conn,
        hh.household_id,
        SavedViewScope::Household,
        None,
        "Семейный mine",
        FilterSpec {
            assignee: AssigneeFilter::Mine,
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("create household view");

    let err = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::View {
            view_id: hh_mine.id,
            user_id: None,
        },
        None,
        &BulkOperation::Delete,
        true,
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("household mine view without user_id must be Validation");
    assert!(matches!(err, DomainError::Validation(_)));
}

#[tokio::test]
async fn bulk_undo_partial_version_checks_detach_and_archive_retry() {
    let db = support::db().await;
    let hh = support::create_household(&db.pool).await;
    // `support::create_item` пишет события с `Utc::now()`; ставим `now` позже,
    // чтобы события массовых операций были последними в `item_events`.
    let now = chrono::Utc::now() + Duration::seconds(5);
    let owner = hh.owner();
    let member = hh.member();
    let mut conn = db.pool.acquire().await.expect("conn");

    let target_list = lists::create(&mut conn, hh.household_id, ListKind::Tasks, "Второй", now)
        .await
        .unwrap();
    let doomed_list = lists::create(
        &mut conn,
        hh.household_id,
        ListKind::Tasks,
        "Удаляемый",
        now,
    )
    .await
    .unwrap();

    let t1 = support::create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "T1"),
    )
    .await;
    let t2 = support::create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "T2"),
    )
    .await;
    let t3 = support::create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "T3"),
    )
    .await;
    let t4 = support::create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "T4"),
    )
    .await;

    // Переносим t1, t2, t4 в target_list, а t3 сначала в doomed_list через отдельный bulk.
    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![t1.id, t2.id, t4.id]),
        None,
        &BulkOperation::MoveList {
            list_id: target_list.id,
        },
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .unwrap();
    let op_id = res.bulk_operation_id.unwrap();

    let res_t3 = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![t3.id]),
        None,
        &BulkOperation::MoveList {
            list_id: doomed_list.id,
        },
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .unwrap();
    let op_t3_id = res_t3.bulk_operation_id.unwrap();

    // t2 редактируем вручную; t4 откатываем одиночным undo; doomed_list удаляем (поднимает version без event).
    let t2_now = items::get(&mut conn, hh.household_id, t2.id).await.unwrap();
    items::update(
        &mut conn,
        hh.household_id,
        &owner,
        t2.id,
        t2_now.version,
        ItemPatch {
            title: Some("T2 edited".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(10),
    )
    .await
    .unwrap();

    items::undo_last(
        &mut conn,
        hh.household_id,
        &owner,
        t4.id,
        now + Duration::seconds(15),
    )
    .await
    .unwrap();

    lists::delete(
        &mut conn,
        hh.household_id,
        doomed_list.id,
        true,
        now + Duration::seconds(20),
    )
    .await
    .unwrap();

    // Чужой member не может откатить операцию owner -> Forbidden.
    let err = bulk::undo(
        &mut conn,
        hh.household_id,
        &member,
        op_id,
        now + Duration::minutes(1),
    )
    .await
    .expect_err("member cannot undo owner's bulk op");
    assert!(matches!(err, DomainError::Forbidden(_)));

    // Истёкшее окно -> Conflict(undo_window_expired).
    let err = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        op_id,
        now + Duration::minutes(items::UNDO_WINDOW_MINUTES + 1),
    )
    .await
    .expect_err("expired window");
    match err {
        DomainError::Conflict { details, .. } => {
            assert_eq!(details["reason"], items::UNDO_WINDOW_EXPIRED);
        }
        other => panic!("expected Conflict, got {other:?}"),
    }

    // Откат op_t3: t3 изменён удалением списка без item_events -> ModifiedAfter, undone_count = 0.
    let undo_t3 = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        op_t3_id,
        now + Duration::minutes(1),
    )
    .await
    .unwrap();
    assert_eq!(undo_t3.undone_count, 0);
    assert_eq!(
        undo_t3.skipped,
        vec![BulkSkipped {
            item_id: t3.id,
            reason: BulkSkipReason::ModifiedAfter,
        }]
    );

    // Частичный откат op_id: t1 откачен, t2 -> ModifiedAfter, t4 -> AlreadyUndone.
    let undo_res = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        op_id,
        now + Duration::minutes(1),
    )
    .await
    .unwrap();
    assert_eq!(undo_res.undone_ids, vec![t1.id]);
    assert!(undo_res.skipped.contains(&BulkSkipped {
        item_id: t2.id,
        reason: BulkSkipReason::ModifiedAfter,
    }));
    assert!(undo_res.skipped.contains(&BulkSkipped {
        item_id: t4.id,
        reason: BulkSkipReason::AlreadyUndone,
    }));
    let restored_t1 = items::get(&mut conn, hh.household_id, t1.id).await.unwrap();
    assert_eq!(restored_t1.list_id, hh.tasks_list_id);

    // Повторный откат -> Conflict(already_undone).
    let err = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        op_id,
        now + Duration::minutes(2),
    )
    .await
    .expect_err("already undone");
    match err {
        DomainError::Conflict { details, .. } => {
            assert_eq!(details["reason"], "already_undone");
        }
        other => panic!("expected Conflict, got {other:?}"),
    }

    // Архивный исходный список -> ListUnavailable, undone_at не ставится, после разархивирования откат срабатывает.
    let source_list = lists::create(&mut conn, hh.household_id, ListKind::Tasks, "Исходный", now)
        .await
        .unwrap();
    let t_arch = support::create_item(
        &db.pool,
        &hh,
        source_list.id,
        &owner,
        support::new_item(source_list.id, "Из архивируемого"),
    )
    .await;
    let moved = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![t_arch.id]),
        None,
        &BulkOperation::MoveList {
            list_id: target_list.id,
        },
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .unwrap();
    let moved_op = moved.bulk_operation_id.unwrap();

    lists::update(
        &mut conn,
        hh.household_id,
        source_list.id,
        None,
        Some(true),
        true,
        now + Duration::seconds(5),
    )
    .await
    .unwrap();

    let blocked = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        moved_op,
        now + Duration::minutes(1),
    )
    .await
    .unwrap();
    assert_eq!(blocked.undone_count, 0);
    assert_eq!(
        blocked.skipped,
        vec![BulkSkipped {
            item_id: t_arch.id,
            reason: BulkSkipReason::ListUnavailable,
        }]
    );

    lists::update(
        &mut conn,
        hh.household_id,
        source_list.id,
        None,
        Some(false),
        true,
        now + Duration::minutes(2),
    )
    .await
    .unwrap();

    let retried = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        moved_op,
        now + Duration::minutes(3),
    )
    .await
    .unwrap();
    assert_eq!(retried.undone_ids, vec![t_arch.id]);

    // Узкое исключение `members::detach` на уже удалённой строке: после массового удаления
    // назначенной на member задачи удаляем member (version += 1 без item_events), затем bulk::undo
    // восстанавливает задачу с assignee_user_id = None.
    let mut assigned_input = support::new_item(hh.tasks_list_id, "Назначена ушедшему");
    assigned_input.assignee_user_id = Some(hh.member_id);
    let assigned_task =
        support::create_item(&db.pool, &hh, hh.tasks_list_id, &owner, assigned_input).await;

    let del_res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![assigned_task.id]),
        None,
        &BulkOperation::Delete,
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .unwrap();
    let del_op = del_res.bulk_operation_id.unwrap();

    members::remove(
        &mut conn,
        hh.household_id,
        &owner,
        hh.member_id,
        now + Duration::seconds(10),
    )
    .await
    .unwrap();

    let undo_del = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        del_op,
        now + Duration::minutes(1),
    )
    .await
    .unwrap();
    assert_eq!(undo_del.undone_ids, vec![assigned_task.id]);
    let restored_assigned = items::get(&mut conn, hh.household_id, assigned_task.id)
        .await
        .unwrap();
    assert_eq!(restored_assigned.assignee_user_id, None);
    assert!(restored_assigned.deleted_at.is_none());
}

#[tokio::test]
async fn bulk_api_auth_validation_and_error_order() {
    let db = support::db().await;
    let hh = support::create_household(&db.pool).await;
    let now = support::utc(2026, 12, 20, 9, 0);
    let app = app_at(&db.pool, now);

    let read_token = support::issue_token(&db.pool, hh.household_id, &["ha:read"]).await;
    let write_token =
        support::issue_token(&db.pool, hh.household_id, &["ha:read", "ha:write"]).await;

    // 403 при отсутствии ha:write проверяется ДО разбора битого JSON.
    let (status, body) = send_raw(
        &app,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&read_token),
        Some("application/json"),
        "{not-json",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "forbidden");

    // Конфликтующие цели (item_ids + filter) -> 422.
    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&write_token),
        Some(json!({
            "item_ids": [Uuid::now_v7()],
            "filter": {},
            "operation": { "type": "delete" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    // Отсутствующая цель -> 422.
    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&write_token),
        Some(json!({
            "operation": { "type": "delete" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    // Неизвестное поле -> 422.
    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&write_token),
        Some(json!({
            "item_ids": [Uuid::now_v7()],
            "operation": { "type": "delete" },
            "extra": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    // Невалидный reschedule (2 поля) -> 422.
    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&write_token),
        Some(json!({
            "item_ids": [Uuid::now_v7()],
            "operation": {
                "type": "reschedule",
                "preset": "today",
                "due_date": "2026-12-25"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    // Чужой/неактивный user_id с filter -> 422.
    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&write_token),
        Some(json!({
            "filter": {},
            "user_id": Uuid::now_v7(),
            "operation": { "type": "delete" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    // Чужой personal view с assignee = mine без user_id -> 404 ДО mine 422!
    let mut conn = db.pool.acquire().await.expect("conn");
    let personal_mine = saved_views::create(
        &mut conn,
        hh.household_id,
        SavedViewScope::Personal,
        Some(hh.owner_id),
        "Личный mine",
        FilterSpec {
            assignee: AssigneeFilter::Mine,
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("create personal view");

    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&write_token),
        Some(json!({
            "view_id": personal_mine.id,
            "operation": { "type": "complete" },
            "dry_run": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "not_found");

    // Невалидный UUID в /items/bulk/{id}/undo -> JSON 422.
    let (status, body) = send_raw(
        &app,
        Method::POST,
        "/api/v1/items/bulk/not-a-uuid/undo",
        Some(&write_token),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    // Несуществующий bulk_id в /undo -> 404.
    let (status, body) = send_raw(
        &app,
        Method::POST,
        &format!("/api/v1/items/bulk/{}/undo", Uuid::now_v7()),
        Some(&write_token),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "not_found");
}

#[tokio::test]
async fn bulk_api_view_dry_run_apply_and_undo_with_clock() {
    let db = support::db().await;
    let hh = support::create_household(&db.pool).await;
    let owner = hh.owner();
    // `support::create_item` пишет события с `Utc::now()`; ставим `t0` позже,
    // чтобы событие bulk-операции было последним в `item_events`.
    let t0 = Utc::now() + Duration::seconds(5);
    let today_msk = t0.with_timezone(&chrono_tz::Europe::Moscow).date_naive();
    let tomorrow_msk = today_msk + Duration::days(1);

    let mut task_input = support::new_item(hh.tasks_list_id, "Позвонить врачу");
    task_input.due_date = Some(today_msk);
    task_input.assignee_user_id = Some(hh.owner_id);
    let task = support::create_item(&db.pool, &hh, hh.tasks_list_id, &owner, task_input).await;

    let mut conn = db.pool.acquire().await.expect("conn");
    let view = saved_views::create(
        &mut conn,
        hh.household_id,
        SavedViewScope::Personal,
        Some(hh.owner_id),
        "Мои задачи",
        FilterSpec {
            assignee: AssigneeFilter::Mine,
            ..FilterSpec::default()
        },
        t0,
    )
    .await
    .expect("create view");

    let write_token =
        support::issue_token(&db.pool, hh.household_id, &["ha:read", "ha:write"]).await;
    let app_t0 = app_at(&db.pool, t0);

    // 1. dry_run = true -> 200, bulk_operation_id = null, БД не меняется.
    let (status, dry_body) = support::request(
        &app_t0,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&write_token),
        Some(json!({
            "view_id": view.id,
            "user_id": hh.owner_id,
            "operation": { "type": "reschedule", "preset": "tomorrow" },
            "dry_run": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{dry_body}");
    assert!(
        dry_body
            .as_object()
            .expect("object")
            .contains_key("bulk_operation_id")
    );
    assert_eq!(dry_body["bulk_operation_id"], Value::Null);
    assert_eq!(dry_body["applied_count"], 1);
    assert_eq!(dry_body["applied_ids"], json!([task.id]));

    let unchanged = items::get(&mut conn, hh.household_id, task.id)
        .await
        .unwrap();
    assert_eq!(unchanged.due_date, Some(today_msk));

    // 2. dry_run = false -> 200, возвращает bulk_operation_id и переносит срок на завтра.
    let (status, apply_body) = support::request(
        &app_t0,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&write_token),
        Some(json!({
            "view_id": view.id,
            "user_id": hh.owner_id,
            "actor_user_id": hh.owner_id,
            "operation": { "type": "reschedule", "preset": "tomorrow" },
            "dry_run": false
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{apply_body}");
    let bulk_op_id = apply_body["bulk_operation_id"]
        .as_str()
        .expect("bulk_operation_id string");
    assert_eq!(apply_body["applied_count"], 1);

    let updated = items::get(&mut conn, hh.household_id, task.id)
        .await
        .unwrap();
    assert_eq!(updated.due_date, Some(tomorrow_msk));

    // 3. Undo спустя 11 минут -> 409 conflict + undo_window_expired.
    let app_expired = app_at(&db.pool, t0 + Duration::minutes(11));
    let (status, expired_body) = send_raw(
        &app_expired,
        Method::POST,
        &format!("/api/v1/items/bulk/{bulk_op_id}/undo"),
        Some(&write_token),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{expired_body}");
    assert_eq!(expired_body["error"]["code"], "conflict");
    assert_eq!(
        expired_body["error"]["details"]["reason"],
        "undo_window_expired"
    );

    // 4. Undo в пределах 10 минут -> 200, срок возвращается на today_msk.
    let app_t1 = app_at(&db.pool, t0 + Duration::minutes(2));
    let (status, undo_body) = send_raw(
        &app_t1,
        Method::POST,
        &format!("/api/v1/items/bulk/{bulk_op_id}/undo"),
        Some(&write_token),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undo_body}");
    assert_eq!(undo_body["bulk_operation_id"], bulk_op_id);
    assert_eq!(undo_body["undone_count"], 1);
    assert_eq!(undo_body["undone_ids"], json!([task.id]));

    let restored = items::get(&mut conn, hh.household_id, task.id)
        .await
        .unwrap();
    assert_eq!(restored.due_date, Some(today_msk));

    // 5. Повторный undo -> 409 conflict + already_undone.
    let (status, repeat_body) = send_raw(
        &app_t1,
        Method::POST,
        &format!("/api/v1/items/bulk/{bulk_op_id}/undo"),
        Some(&write_token),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{repeat_body}");
    assert_eq!(repeat_body["error"]["code"], "conflict");
    assert_eq!(repeat_body["error"]["details"]["reason"], "already_undone");
}
