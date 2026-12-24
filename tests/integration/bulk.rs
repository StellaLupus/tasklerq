//! Интеграционные тесты репозитория массовых операций (`bulk::apply`, `bulk::undo`).

use crate::support;
use crate::support::notifications::{
    block_count, button_of, local_utc, quiet_off, quiet_settings, set_notifications,
    tick_and_deliver,
};
use crate::support::telegram::{Harness, buttons};

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tasklerq::config::RetentionConfig;
use tasklerq::domain::bulk::{
    BulkDuePreset, BulkOperation, BulkReschedule, BulkSkipReason, BulkSkipped, BulkTarget,
    MAX_BULK_ITEMS,
};
use tasklerq::domain::error::DomainError;
use tasklerq::domain::models::{
    Actor, ActorType, Item, ItemPatch, ItemStatus, ListKind, NewItem, RecurrenceFreq,
    RecurrenceInput,
};
use tasklerq::domain::recurrence::parse_timezone;
use tasklerq::domain::search::{AssigneeFilter, FilterSpec, SavedViewScope};
use tasklerq::domain::validation::validate_new_item;
use tasklerq::http::router::{AppState, build_router};
use tasklerq::jobs::domain::DomainTicker;
use tasklerq::jobs::retention;
use tasklerq::security_audit::Audit;
use tasklerq::storage::repositories::{bulk, items, lists, members, saved_views};
use tasklerq::telegram::bot::notify::BATCH_PAGE_SIZE;
use tower::ServiceExt;
use uuid::Uuid;

async fn create_item_at(
    pool: &PgPool,
    hh: &support::TestHousehold,
    list_id: Uuid,
    actor: &Actor,
    item: NewItem,
    created_at: DateTime<Utc>,
) -> Item {
    let mut conn = pool.acquire().await.expect("connection");
    let list = lists::get(&mut conn, hh.household_id, list_id)
        .await
        .expect("list");
    let tz = parse_timezone("Europe/Moscow").expect("timezone");
    let today = created_at.with_timezone(&tz).date_naive();
    let assignee = item.assignee_user_id;
    let validated =
        validate_new_item(list.kind, "Europe/Moscow", item, today).expect("item should validate");
    items::create(
        &mut conn,
        hh.household_id,
        actor,
        list_id,
        validated,
        assignee,
        created_at,
    )
    .await
    .expect("item should be created")
}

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

    // Явная DueAt: на all-day событии -> IncompatibleDueKind; на timed-событии -> сдвигает
    // due_at и end_at; на задаче -> ставится due_at и очищается due_date.
    let mut allday_ev_input = support::new_item(hh.events_list_id, "Выходной");
    allday_ev_input.due_date = Some(NaiveDate::from_ymd_opt(2026, 12, 26).unwrap());
    let allday_event =
        support::create_item(&db.pool, &hh, hh.events_list_id, &owner, allday_ev_input).await;

    let explicit_at = support::utc(2026, 12, 29, 13, 0);
    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![allday_event.id, event.id, timed_task.id]),
        None,
        &BulkOperation::Reschedule(BulkReschedule::DueAt(explicit_at)),
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule due_at");
    assert_eq!(res.applied_count, 2);
    assert!(res.applied_ids.contains(&event.id));
    assert!(res.applied_ids.contains(&timed_task.id));
    assert_eq!(
        res.skipped,
        vec![BulkSkipped {
            item_id: allday_event.id,
            reason: BulkSkipReason::IncompatibleDueKind,
        }]
    );
    let moved_event = items::get(&mut conn, hh.household_id, event.id)
        .await
        .unwrap();
    assert_eq!(moved_event.due_at, Some(explicit_at));
    assert_eq!(moved_event.end_at, Some(explicit_at + Duration::hours(2)));
    let moved_task = items::get(&mut conn, hh.household_id, timed_task.id)
        .await
        .unwrap();
    assert_eq!(moved_task.due_at, Some(explicit_at));
    assert_eq!(moved_task.due_date, None);
}

#[tokio::test]
async fn bulk_apply_dry_run_and_zero_applied_do_not_write_bulk_operations() {
    let db = support::db().await;
    let hh = support::create_household(&db.pool).await;
    let now = support::utc(2026, 12, 20, 9, 0);
    let owner = hh.owner();

    let open_task = support::create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "Проверить dry_run"),
    )
    .await;
    let mut already_assigned_input = support::new_item(hh.tasks_list_id, "Уже на участнике");
    already_assigned_input.assignee_user_id = Some(hh.member_id);
    let already_assigned = support::create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        already_assigned_input,
    )
    .await;
    let done_task = support::create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "Уже выполнена"),
    )
    .await;
    let shop_item = support::create_item(
        &db.pool,
        &hh,
        hh.shopping_list_id,
        &owner,
        support::new_item(hh.shopping_list_id, "Хлеб"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("conn");
    items::complete(
        &mut conn,
        hh.household_id,
        &owner,
        done_task.id,
        None,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete done_task");

    let events_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM item_events WHERE household_id = $1")
            .bind(hh.household_id)
            .fetch_one(&mut *conn)
            .await
            .unwrap();

    // Смешанный батч в dry_run = true: возвращает точный план без записи в item_events и bulk_operations.
    let mixed_ids = vec![
        open_task.id,
        already_assigned.id,
        done_task.id,
        shop_item.id,
    ];
    let op = BulkOperation::Assign {
        assignee_user_id: Some(hh.member_id),
    };
    let dry = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(mixed_ids.clone()),
        None,
        &op,
        true,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("dry_run mixed apply");
    assert_eq!(dry.bulk_operation_id, None);
    assert_eq!(dry.applied_ids, vec![open_task.id]);
    assert_eq!(dry.skipped.len(), 3);
    assert!(dry.skipped.contains(&BulkSkipped {
        item_id: already_assigned.id,
        reason: BulkSkipReason::Unchanged,
    }));
    assert!(dry.skipped.contains(&BulkSkipped {
        item_id: done_task.id,
        reason: BulkSkipReason::AlreadyDone,
    }));
    assert!(dry.skipped.contains(&BulkSkipped {
        item_id: shop_item.id,
        reason: BulkSkipReason::UnsupportedForKind,
    }));

    let events_after_dry: i64 =
        sqlx::query_scalar("SELECT count(*) FROM item_events WHERE household_id = $1")
            .bind(hh.household_id)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    assert_eq!(events_after_dry, events_before);

    let op_rows_after_dry: i64 =
        sqlx::query_scalar("SELECT count(*) FROM bulk_operations WHERE household_id = $1")
            .bind(hh.household_id)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    assert_eq!(op_rows_after_dry, 0);

    // При applied_count == 0 запись в bulk_operations не создаётся.
    let zero = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![open_task.id]),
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
            item_id: open_task.id,
            reason: BulkSkipReason::Unchanged,
        }]
    );

    let op_rows_after_zero: i64 =
        sqlx::query_scalar("SELECT count(*) FROM bulk_operations WHERE household_id = $1")
            .bind(hh.household_id)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    assert_eq!(op_rows_after_zero, 0);

    // Тот же смешанный батч в dry_run = false даёт тождественные applied_ids и skipped.
    let real = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(mixed_ids),
        None,
        &op,
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("real mixed apply");
    assert!(real.bulk_operation_id.is_some());
    assert_eq!(real.applied_count, dry.applied_count);
    assert_eq!(real.applied_ids, dry.applied_ids);
    assert_eq!(real.skipped, dry.skipped);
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

    // Неактивный user_id с filter и с item_ids -> Validation.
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
    .expect_err("foreign user_id with filter");
    assert!(matches!(err, DomainError::Validation(_)));

    let err = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![Uuid::now_v7()]),
        Some(Uuid::now_v7()),
        &BulkOperation::Delete,
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("foreign user_id with item_ids");
    assert!(matches!(err, DomainError::Validation(_)));

    // Неактивный/чужой assignee -> Validation.
    let err = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![Uuid::now_v7()]),
        None,
        &BulkOperation::Assign {
            assignee_user_id: Some(Uuid::now_v7()),
        },
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("foreign assignee");
    assert!(matches!(err, DomainError::Validation(_)));

    // Чужой целевой список из другого household -> Validation.
    let other_hh = support::create_household(&db.pool).await;
    let err = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![Uuid::now_v7()]),
        None,
        &BulkOperation::MoveList {
            list_id: other_hh.tasks_list_id,
        },
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("foreign target list");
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

    // Чужой/неактивный user_id с filter и с item_ids -> 422.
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

    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&write_token),
        Some(json!({
            "item_ids": [Uuid::now_v7()],
            "user_id": Uuid::now_v7(),
            "operation": { "type": "delete" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    // reschedule с одним заданным полем и явным null у соседнего -> 200 OK.
    let owner = hh.owner();
    let task_for_null_reschedule = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "Перенос с явным null"),
        now - Duration::minutes(1),
    )
    .await;
    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&write_token),
        Some(json!({
            "item_ids": [task_for_null_reschedule.id],
            "operation": {
                "type": "reschedule",
                "preset": "today",
                "due_at": null
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["applied_ids"], json!([task_for_null_reschedule.id]));
    let mut conn = db.pool.acquire().await.expect("conn");
    let rescheduled_null = items::get(&mut conn, hh.household_id, task_for_null_reschedule.id)
        .await
        .expect("reload task_for_null_reschedule");
    assert_eq!(
        rescheduled_null.due_date,
        Some(NaiveDate::from_ymd_opt(2026, 12, 20).unwrap())
    );
    assert!(rescheduled_null.due_at.is_none());

    // 403 на /items/bulk/{id}/undo без ha:write (проверяется до валидации UUID).
    let (status, body) = send_raw(
        &app,
        Method::POST,
        "/api/v1/items/bulk/not-a-uuid/undo",
        Some(&read_token),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "forbidden");

    // Чужой personal view с assignee = mine без user_id -> 404 ДО mine 422!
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
    // Фиксированные метки времени гарантируют `created_at < t0`, без гонки с `Utc::now()`.
    let created_at = support::utc(2026, 12, 20, 8, 55);
    let t0 = support::utc(2026, 12, 20, 9, 0);
    let today_msk = t0.with_timezone(&chrono_tz::Europe::Moscow).date_naive();
    let tomorrow_msk = today_msk + Duration::days(1);

    let mut task_input = support::new_item(hh.tasks_list_id, "Позвонить врачу");
    task_input.due_date = Some(today_msk);
    task_input.assignee_user_id = Some(hh.owner_id);
    let task = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        task_input,
        created_at,
    )
    .await;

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

#[tokio::test]
async fn bulk_apply_filter_view_happy_path_and_viewer_timezone() {
    let db = support::db().await;
    let hh = support::create_household(&db.pool).await;
    let owner = hh.owner();
    // 2026-12-20 18:00 UTC:
    // - Europe/Moscow (UTC+3): 2026-12-20 21:00 (сегодня = 2026-12-20)
    // - Asia/Vladivostok (UTC+10): 2026-12-21 04:00 (сегодня = 2026-12-21)
    let created_at = support::utc(2026, 12, 20, 17, 50);
    let now = support::utc(2026, 12, 20, 18, 0);

    let mut conn = db.pool.acquire().await.expect("conn");
    sqlx::query("UPDATE users SET timezone = 'Asia/Vladivostok' WHERE id = $1")
        .bind(hh.member_id)
        .execute(&mut *conn)
        .await
        .expect("set member timezone");

    let mut t_filter = support::new_item(hh.tasks_list_id, "Срочный отчёт");
    t_filter.tags = vec!["квартал".into()];
    let t_filter = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        t_filter,
        created_at,
    )
    .await;

    let mut t_other = support::new_item(hh.tasks_list_id, "Другая задача");
    t_other.tags = vec!["дом".into()];
    let t_other =
        create_item_at(&db.pool, &hh, hh.tasks_list_id, &owner, t_other, created_at).await;

    // 1. Happy-path BulkTarget::Filter (репозиторий) с личным часовым поясом viewer_user_id (Today -> 2026-12-21).
    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::Filter {
            filter: FilterSpec {
                tags: vec!["квартал".into()],
                ..FilterSpec::default()
            },
            user_id: Some(hh.member_id),
        },
        None,
        &BulkOperation::Reschedule(BulkReschedule::Preset(BulkDuePreset::Today)),
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("filter apply with viewer timezone");
    assert_eq!(res.applied_ids, vec![t_filter.id]);
    assert!(res.skipped.is_empty());

    let after_today = items::get(&mut conn, hh.household_id, t_filter.id)
        .await
        .unwrap();
    assert_eq!(
        after_today.due_date,
        Some(NaiveDate::from_ymd_opt(2026, 12, 21).unwrap())
    );
    let untouched = items::get(&mut conn, hh.household_id, t_other.id)
        .await
        .unwrap();
    assert_eq!(untouched.due_date, None);

    // 2. Личный часовой пояс для Tomorrow (2026-12-22) и NextWeek (2026-12-28 для задачи без срока).
    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![t_filter.id]),
        Some(hh.member_id),
        &BulkOperation::Reschedule(BulkReschedule::Preset(BulkDuePreset::Tomorrow)),
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("tomorrow in viewer tz");
    assert_eq!(res.applied_ids, vec![t_filter.id]);
    let after_tomorrow = items::get(&mut conn, hh.household_id, t_filter.id)
        .await
        .unwrap();
    assert_eq!(
        after_tomorrow.due_date,
        Some(NaiveDate::from_ymd_opt(2026, 12, 22).unwrap())
    );

    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![t_other.id]),
        Some(hh.member_id),
        &BulkOperation::Reschedule(BulkReschedule::Preset(BulkDuePreset::NextWeek)),
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("next_week in viewer tz");
    assert_eq!(res.applied_ids, vec![t_other.id]);
    let after_next_week = items::get(&mut conn, hh.household_id, t_other.id)
        .await
        .unwrap();
    assert_eq!(
        after_next_week.due_date,
        Some(NaiveDate::from_ymd_opt(2026, 12, 28).unwrap())
    );

    // 3. Happy-path BulkTarget::View (репозиторий).
    let hh_view = saved_views::create(
        &mut conn,
        hh.household_id,
        SavedViewScope::Household,
        None,
        "Квартальные",
        FilterSpec {
            tags: vec!["квартал".into()],
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("create household view");

    let res = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::View {
            view_id: hh_view.id,
            user_id: Some(hh.member_id),
        },
        None,
        &BulkOperation::Assign {
            assignee_user_id: Some(hh.member_id),
        },
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("view apply");
    assert_eq!(res.applied_ids, vec![t_filter.id]);

    // 4. Happy-path POST /api/v1/items/bulk с `filter` и `user_id` (личный часовой пояс через HTTP).
    let write_token =
        support::issue_token(&db.pool, hh.household_id, &["ha:read", "ha:write"]).await;
    let app = app_at(&db.pool, now);
    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&write_token),
        Some(json!({
            "filter": { "tags": ["дом"] },
            "user_id": hh.member_id,
            "operation": { "type": "reschedule", "preset": "today" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["applied_ids"], json!([t_other.id]));
    let after_http = items::get(&mut conn, hh.household_id, t_other.id)
        .await
        .unwrap();
    assert_eq!(
        after_http.due_date,
        Some(NaiveDate::from_ymd_opt(2026, 12, 21).unwrap())
    );
}

#[tokio::test]
async fn bulk_apply_rejects_over_100_by_filter_without_modifying_items() {
    let db = support::db().await;
    let hh = support::create_household(&db.pool).await;
    let owner = hh.owner();
    let now = support::utc(2026, 12, 20, 9, 0);

    let mut conn = db.pool.acquire().await.expect("conn");
    for i in 0..=MAX_BULK_ITEMS {
        sqlx::query(
            "INSERT INTO items (
                 id, household_id, list_id, title, status, priority, source,
                 created_by_user_id, created_at, updated_at
             )
             VALUES ($1, $2, $3, $4, 'open', 'normal', 'api', $5, $6, $6)",
        )
        .bind(Uuid::now_v7())
        .bind(hh.household_id)
        .bind(hh.tasks_list_id)
        .bind(format!("Задача #{i}"))
        .bind(hh.owner_id)
        .bind(now - Duration::minutes(1))
        .execute(&mut *conn)
        .await
        .expect("insert bulk item");
    }

    // Репозиторий: 101 задача по фильтру -> Validation.
    let err = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::Filter {
            filter: FilterSpec::default(),
            user_id: None,
        },
        None,
        &BulkOperation::Complete,
        false,
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("over 100 by filter");
    assert!(matches!(err, DomainError::Validation(_)));

    // HTTP: 101 задача по фильтру -> 422, и ни один элемент не изменён.
    let write_token =
        support::issue_token(&db.pool, hh.household_id, &["ha:read", "ha:write"]).await;
    let app = app_at(&db.pool, now);
    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/items/bulk",
        Some(&write_token),
        Some(json!({
            "filter": {},
            "operation": { "type": "complete" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    let done_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items WHERE household_id = $1 AND status = 'done'",
    )
    .bind(hh.household_id)
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(done_count, 0);
}

#[tokio::test]
async fn bulk_undo_event_advance_detach_negatives_and_single_undo_edge_cases() {
    let db = support::isolated_db().await;
    let hh = support::create_household(&db.pool).await;
    let owner = hh.owner();
    let member = hh.member();
    let created_at = support::utc(2026, 12, 20, 8, 50);
    let t0 = support::utc(2026, 12, 20, 9, 0);
    let mut conn = db.pool.acquire().await.expect("conn");

    // 1. `modified_after` после `jobs::domain::apply_event_advance` (сдвиг повторяющегося
    // события без записи в `item_events`).
    let mut rec_ev_input = support::new_item(hh.events_list_id, "Ежедневная планерка");
    rec_ev_input.due_at = Some(support::utc(2026, 12, 20, 10, 0));
    rec_ev_input.end_at = Some(support::utc(2026, 12, 20, 11, 0));
    rec_ev_input.recurrence = Some(RecurrenceInput {
        freq: RecurrenceFreq::Daily,
        interval: Some(1),
        byweekday: vec![],
        until: None,
        timezone: None,
        anchor_date: None,
        month_rule: None,
    });
    let rec_event = create_item_at(
        &db.pool,
        &hh,
        hh.events_list_id,
        &owner,
        rec_ev_input,
        created_at,
    )
    .await;

    let ev_bulk = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![rec_event.id]),
        None,
        &BulkOperation::Assign {
            assignee_user_id: Some(hh.member_id),
        },
        false,
        "Europe/Moscow",
        t0,
    )
    .await
    .expect("bulk assign recurring event");
    let ev_op_id = ev_bulk.bulk_operation_id.unwrap();

    // Продвигаем повторяющееся событие доменным тикером (version += 1 без item_events).
    let advanced = DomainTicker::new(db.pool.clone())
        .tick(support::utc(2026, 12, 20, 12, 0))
        .await
        .expect("domain ticker tick");
    assert_eq!(advanced, 1);

    let ev_undo = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        ev_op_id,
        t0 + Duration::minutes(2),
    )
    .await
    .expect("undo after event advance");
    assert_eq!(ev_undo.undone_count, 0);
    assert_eq!(
        ev_undo.skipped,
        vec![BulkSkipped {
            item_id: rec_event.id,
            reason: BulkSkipReason::ModifiedAfter,
        }]
    );

    // 2. Негативная ветка исключения `members::detach`: `prev_assignee` всё ещё активен -> ModifiedAfter.
    let mut active_prev_input = support::new_item(hh.tasks_list_id, "Активный исполнитель");
    active_prev_input.assignee_user_id = Some(hh.member_id);
    let active_prev_task = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &member,
        active_prev_input,
        created_at,
    )
    .await;
    let del_active = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![active_prev_task.id]),
        None,
        &BulkOperation::Delete,
        false,
        "Europe/Moscow",
        t0,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE items SET assignee_user_id = NULL, version = version + 1 WHERE id = $1")
        .bind(active_prev_task.id)
        .execute(&mut *conn)
        .await
        .unwrap();
    let undo_active_prev = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        del_active.bulk_operation_id.unwrap(),
        t0 + Duration::minutes(2),
    )
    .await
    .unwrap();
    assert_eq!(undo_active_prev.undone_count, 0);
    assert_eq!(
        undo_active_prev.skipped,
        vec![BulkSkipped {
            item_id: active_prev_task.id,
            reason: BulkSkipReason::ModifiedAfter,
        }]
    );

    // 3. Одиночный `items::undo_last` при возврате к `Done` не создаёт новую доставку `Assignment`.
    let mut done_assign_input = support::new_item(hh.tasks_list_id, "Завершённая с исполнителем");
    done_assign_input.assignee_user_id = Some(hh.member_id);
    let done_assign = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &member,
        done_assign_input,
        created_at,
    )
    .await;
    let completed = items::complete(
        &mut conn,
        hh.household_id,
        &owner,
        done_assign.id,
        None,
        "Europe/Moscow",
        t0,
    )
    .await
    .unwrap();
    items::update(
        &mut conn,
        hh.household_id,
        &owner,
        done_assign.id,
        completed.version,
        ItemPatch {
            assignee_user_id: tasklerq::domain::models::Field::Null,
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        t0 + Duration::seconds(10),
    )
    .await
    .unwrap();
    let deliveries_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_deliveries
         WHERE item_id = $1 AND kind = 'assignment'",
    )
    .bind(done_assign.id)
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    let undone_done = items::undo_last(
        &mut conn,
        hh.household_id,
        &owner,
        done_assign.id,
        t0 + Duration::seconds(20),
    )
    .await
    .unwrap();
    assert_eq!(undone_done.status, ItemStatus::Done);
    assert_eq!(undone_done.assignee_user_id, Some(hh.member_id));
    let deliveries_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_deliveries
         WHERE item_id = $1 AND kind = 'assignment'",
    )
    .bind(done_assign.id)
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(deliveries_after, deliveries_before);

    // 4. Подготовка трёх задач с исполнителем `member_id` до его удаления:
    // - `version_plus_two`: удаляем через bulk, после `members::remove` поднимаем version ещё на +1 -> ModifiedAfter;
    // - `unassigned_bulk`: снимаем исполнителя через bulk::apply(Assign(None)), удаляем member -> undo ставит NULL;
    // - `single_undo_task`: снимаем исполнителя через items::update, удаляем member -> items::undo_last ставит NULL.
    let mut v2_input = support::new_item(hh.tasks_list_id, "Версия +2");
    v2_input.assignee_user_id = Some(hh.member_id);
    let v2_task = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &member,
        v2_input,
        created_at,
    )
    .await;
    let del_v2 = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![v2_task.id]),
        None,
        &BulkOperation::Delete,
        false,
        "Europe/Moscow",
        t0,
    )
    .await
    .unwrap();

    let mut unassign_bulk_input = support::new_item(hh.tasks_list_id, "Массовое снятие");
    unassign_bulk_input.assignee_user_id = Some(hh.member_id);
    let unassign_bulk_task = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &member,
        unassign_bulk_input,
        created_at,
    )
    .await;
    let unassign_bulk = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![unassign_bulk_task.id]),
        None,
        &BulkOperation::Assign {
            assignee_user_id: None,
        },
        false,
        "Europe/Moscow",
        t0,
    )
    .await
    .unwrap();

    let mut single_undo_input = support::new_item(hh.tasks_list_id, "Одиночный undo");
    single_undo_input.assignee_user_id = Some(hh.member_id);
    let single_undo_task = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &member,
        single_undo_input,
        created_at,
    )
    .await;
    items::update(
        &mut conn,
        hh.household_id,
        &owner,
        single_undo_task.id,
        single_undo_task.version,
        ItemPatch {
            assignee_user_id: tasklerq::domain::models::Field::Null,
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        t0,
    )
    .await
    .unwrap();

    // Удаляем участника из household (`members::detach`).
    members::remove(
        &mut conn,
        hh.household_id,
        &owner,
        hh.member_id,
        t0 + Duration::seconds(30),
    )
    .await
    .unwrap();

    // Поднимаем version у `v2_task` ещё на +1 (итого after.version + 2) -> исключение не срабатывает.
    sqlx::query("UPDATE items SET version = version + 1 WHERE id = $1")
        .bind(v2_task.id)
        .execute(&mut *conn)
        .await
        .unwrap();
    let undo_v2 = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        del_v2.bulk_operation_id.unwrap(),
        t0 + Duration::minutes(2),
    )
    .await
    .unwrap();
    assert_eq!(undo_v2.undone_count, 0);
    assert_eq!(
        undo_v2.skipped,
        vec![BulkSkipped {
            item_id: v2_task.id,
            reason: BulkSkipReason::ModifiedAfter,
        }]
    );

    // Откат массового снятия исполнителя при удалённом участнике -> assignee_user_id = None.
    let undo_unassign = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        unassign_bulk.bulk_operation_id.unwrap(),
        t0 + Duration::minutes(2),
    )
    .await
    .unwrap();
    assert_eq!(undo_unassign.undone_ids, vec![unassign_bulk_task.id]);
    let restored_bulk = items::get(&mut conn, hh.household_id, unassign_bulk_task.id)
        .await
        .unwrap();
    assert_eq!(restored_bulk.assignee_user_id, None);

    // Одиночный `items::undo_last` при удалённом прежнем исполнителе -> assignee_user_id = None.
    let restored_single = items::undo_last(
        &mut conn,
        hh.household_id,
        &owner,
        single_undo_task.id,
        t0 + Duration::minutes(2),
    )
    .await
    .unwrap();
    assert_eq!(restored_single.assignee_user_id, None);
}

#[tokio::test]
async fn bulk_operations_retention_purges_expired_and_keeps_fresh() {
    let db = support::isolated_db().await;
    let hh = support::create_household(&db.pool).await;
    let owner = hh.owner();
    let now = support::utc(2026, 12, 20, 9, 0);
    let old_time = now - Duration::days(10);
    let fresh_time = now - Duration::days(2);

    let t1 = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "Старая массовая операция"),
        old_time - Duration::minutes(1),
    )
    .await;
    let t2 = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "Свежая массовая операция"),
        fresh_time - Duration::minutes(1),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("conn");
    let old_op = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![t1.id]),
        None,
        &BulkOperation::Complete,
        false,
        "Europe/Moscow",
        old_time,
    )
    .await
    .unwrap()
    .bulk_operation_id
    .unwrap();

    let fresh_op = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![t2.id]),
        None,
        &BulkOperation::Complete,
        false,
        "Europe/Moscow",
        fresh_time,
    )
    .await
    .unwrap()
    .bulk_operation_id
    .unwrap();

    let cfg = RetentionConfig {
        updates_days: 30,
        drafts_days: 7,
        llm_runs_days: 30,
        events_days: 90,
        deleted_days: 30,
        outbox_days: 30,
        audit_days: 180,
    };
    let stats = retention::run(&db.pool, &cfg, now)
        .await
        .expect("retention run");
    assert_eq!(stats.purged_bulk_operations, 1);

    let remaining: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM bulk_operations WHERE household_id = $1")
            .bind(hh.household_id)
            .fetch_all(&mut *conn)
            .await
            .unwrap();
    assert_eq!(remaining, vec![fresh_op]);
    assert!(!remaining.contains(&old_op));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_assign_six_open_tasks_delivers_single_batch_with_pagination_and_no_snooze_all() {
    let db = support::isolated_db().await;
    let hh = support::create_household(&db.pool).await;
    let owner = hh.owner();
    let masha_chat: i64 = sqlx::query_scalar("SELECT telegram_user_id FROM users WHERE id = $1")
        .bind(hh.member_id)
        .fetch_one(&db.pool)
        .await
        .expect("member telegram_user_id");
    quiet_off(&db.pool, masha_chat).await;
    set_notifications(
        &db.pool,
        hh.owner_id,
        json!({"digest_enabled": false, "quiet_hours_enabled": false}),
    )
    .await;

    let moscow = chrono_tz::Europe::Moscow;
    let day = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
    let at = local_utc(moscow, day, 12, 0);
    let mut masha_bot = Harness::new(&db.pool, masha_chat).named("Маша");
    masha_bot.freeze_at(at);

    let mut ids = Vec::new();
    for idx in 1..=6 {
        let task = create_item_at(
            &db.pool,
            &hh,
            hh.tasks_list_id,
            &owner,
            support::new_item(hh.tasks_list_id, &format!("Задача для Маши {idx}")),
            at - Duration::minutes(5),
        )
        .await;
        ids.push(task.id);
    }

    // Done и удалённая задачи не должны создавать доставок Assignment.
    let done_task = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "Уже выполнена"),
        at - Duration::minutes(5),
    )
    .await;
    let deleted_task = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "Удалённая задача"),
        at - Duration::minutes(5),
    )
    .await;
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        items::complete(
            &mut conn,
            hh.household_id,
            &owner,
            done_task.id,
            None,
            "Europe/Moscow",
            at - Duration::minutes(2),
        )
        .await
        .unwrap();
        items::soft_delete(
            &mut conn,
            hh.household_id,
            &owner,
            deleted_task.id,
            at - Duration::minutes(2),
        )
        .await
        .unwrap();
        ids.push(done_task.id);
        ids.push(deleted_task.id);

        let res = bulk::apply(
            &mut conn,
            hh.household_id,
            &owner,
            &BulkTarget::ItemIds(ids),
            None,
            &BulkOperation::Assign {
                assignee_user_id: Some(hh.member_id),
            },
            false,
            "Europe/Moscow",
            at,
        )
        .await
        .expect("bulk assign 6 tasks");
        assert_eq!(res.applied_count, 6);
    }

    let deliveries_for_skipped: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_deliveries
         WHERE item_id = ANY($1) AND kind = 'assignment'",
    )
    .bind(vec![done_task.id, deleted_task.id])
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(deliveries_for_skipped, 0);

    let stats = tick_and_deliver(&mut masha_bot, &db.pool, at).await;
    assert_eq!(stats.delivered, 1, "{stats:?}");
    assert_eq!(masha_bot.fake.sent().len(), 1);

    let (message_id, page1) = masha_bot.latest();
    assert!(page1.contains("👤 Назначено: 6 задач"), "{page1}");
    assert!(page1.contains("1/2"), "{page1}");
    assert_eq!(
        block_count(&page1, "👤 назначение"),
        BATCH_PAGE_SIZE,
        "{page1}"
    );
    let page1_labels: Vec<String> = buttons(&page1).into_iter().map(|(l, _)| l).collect();
    assert!(
        page1_labels.iter().any(|l| l.contains("✓ Выполнить все")),
        "{page1_labels:?}"
    );
    assert!(
        page1_labels.iter().any(|l| l.contains("🗑 Убрать")),
        "{page1_labels:?}"
    );
    assert!(
        !page1_labels
            .iter()
            .any(|l| l.contains("Отложить все на час")),
        "bulk assign batch must not show snooze_all: {page1_labels:?}"
    );

    // Листание на 2-ю страницу сохраняет заголовок «👤 Назначено: 6 задач» и отсутствие «Отложить все на час».
    let forward = button_of(&page1, "→");
    masha_bot.press_data(&forward, message_id).await;
    let (same_id, page2) = masha_bot.latest();
    assert_eq!(same_id, message_id);
    assert!(page2.contains("👤 Назначено: 6 задач"), "{page2}");
    assert!(page2.contains("2/2"), "{page2}");
    assert_eq!(block_count(&page2, "👤 назначение"), 1, "{page2}");
    let page2_labels: Vec<String> = buttons(&page2).into_iter().map(|(l, _)| l).collect();
    assert!(
        page2_labels.iter().any(|l| l.contains("✓ Выполнить все")),
        "page 2 must keep complete_all: {page2_labels:?}"
    );
    assert!(
        page2_labels.iter().any(|l| l.contains("🗑 Убрать")),
        "page 2 must keep dismiss: {page2_labels:?}"
    );
    assert!(
        !page2_labels
            .iter()
            .any(|l| l.contains("Отложить все на час")),
        "page 2 must not show snooze_all: {page2_labels:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_undo_restoring_assignee_batches_notifications_and_skips_done_and_deleted_after() {
    let db = support::isolated_db().await;
    let hh = support::create_household(&db.pool).await;
    let owner = hh.owner();
    let petya = hh.member();
    let petya_chat: i64 = sqlx::query_scalar("SELECT telegram_user_id FROM users WHERE id = $1")
        .bind(hh.member_id)
        .fetch_one(&db.pool)
        .await
        .expect("member telegram_user_id");
    quiet_off(&db.pool, petya_chat).await;
    set_notifications(
        &db.pool,
        hh.owner_id,
        json!({"digest_enabled": false, "quiet_hours_enabled": false}),
    )
    .await;

    let moscow = chrono_tz::Europe::Moscow;
    let day = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
    let at = local_utc(moscow, day, 12, 0);
    let mut petya_bot = Harness::new(&db.pool, petya_chat).named("Петя");
    petya_bot.freeze_at(at);

    // 3 открытые задачи, 1 открытая задача (будет удалена до bulk::undo) и 1 завершённая задача
    // изначально на Пете (созданы самим Петей -> 0 начальных доставок).
    let mut open_ids = Vec::new();
    for idx in 1..=3 {
        let mut input = support::new_item(hh.tasks_list_id, &format!("Задача Пети {idx}"));
        input.assignee_user_id = Some(hh.member_id);
        let item = create_item_at(
            &db.pool,
            &hh,
            hh.tasks_list_id,
            &petya,
            input,
            at - Duration::minutes(10),
        )
        .await;
        open_ids.push(item.id);
    }

    let mut deleted_after_input = support::new_item(hh.tasks_list_id, "Удалённая до undo");
    deleted_after_input.assignee_user_id = Some(hh.member_id);
    let deleted_after_item = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &petya,
        deleted_after_input,
        at - Duration::minutes(10),
    )
    .await;

    let mut done_input = support::new_item(hh.tasks_list_id, "Выполненная Пети");
    done_input.assignee_user_id = Some(hh.member_id);
    let done_item = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &petya,
        done_input,
        at - Duration::minutes(10),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("conn");
    items::complete(
        &mut conn,
        hh.household_id,
        &owner,
        done_item.id,
        None,
        "Europe/Moscow",
        at - Duration::minutes(5),
    )
    .await
    .unwrap();

    // Массовое удаление Done-задачи и последующий undo: возврат к Done не создаёт доставки Assignment.
    let del_done_op = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(vec![done_item.id]),
        None,
        &BulkOperation::Delete,
        false,
        "Europe/Moscow",
        at,
    )
    .await
    .unwrap()
    .bulk_operation_id
    .unwrap();

    // Массовое снятие Пети с 4 открытых задач; одну из них затем удаляем до bulk::undo.
    let mut unassign_ids = open_ids.clone();
    unassign_ids.push(deleted_after_item.id);
    let unassign_op = bulk::apply(
        &mut conn,
        hh.household_id,
        &owner,
        &BulkTarget::ItemIds(unassign_ids),
        None,
        &BulkOperation::Assign {
            assignee_user_id: None,
        },
        false,
        "Europe/Moscow",
        at,
    )
    .await
    .unwrap()
    .bulk_operation_id
    .unwrap();

    items::soft_delete(
        &mut conn,
        hh.household_id,
        &owner,
        deleted_after_item.id,
        at + Duration::seconds(30),
    )
    .await
    .unwrap();

    let before_undo: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_deliveries
         WHERE user_id = $1 AND kind = 'assignment'",
    )
    .bind(hh.member_id)
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(before_undo, 0);

    let undo_done_res = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        del_done_op,
        at + Duration::minutes(1),
    )
    .await
    .unwrap();
    assert_eq!(undo_done_res.undone_ids, vec![done_item.id]);

    let done_deliveries: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_deliveries
         WHERE item_id = $1 AND kind = 'assignment'",
    )
    .bind(done_item.id)
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(done_deliveries, 0);

    // Откат массового снятия: 3 нетронутые задачи откатываются с batched = true,
    // а удалённая до undo задача пропускается с ModifiedAfter и не создаёт доставку Assignment.
    let undo_open_res = bulk::undo(
        &mut conn,
        hh.household_id,
        &owner,
        unassign_op,
        at + Duration::minutes(1),
    )
    .await
    .unwrap();
    assert_eq!(undo_open_res.undone_count, 3);
    assert_eq!(
        undo_open_res.skipped,
        vec![BulkSkipped {
            item_id: deleted_after_item.id,
            reason: BulkSkipReason::ModifiedAfter,
        }]
    );

    let deleted_deliveries: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_deliveries
         WHERE item_id = $1 AND kind = 'assignment'",
    )
    .bind(deleted_after_item.id)
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(deleted_deliveries, 0);

    let batched_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_deliveries
         WHERE user_id = $1 AND kind = 'assignment' AND batched = true AND status = 'pending'",
    )
    .bind(hh.member_id)
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(batched_rows, 3);

    let stats = tick_and_deliver(&mut petya_bot, &db.pool, at + Duration::minutes(1)).await;
    assert_eq!(stats.delivered, 1, "{stats:?}");
    assert_eq!(petya_bot.fake.sent().len(), 1);
    let (_, html) = petya_bot.latest();
    assert!(html.contains("👤 Назначено: 3 задачи"), "{html}");
    assert_eq!(block_count(&html, "👤 назначение"), 3, "{html}");
    assert!(
        !html.contains("Отложить все на час"),
        "bulk undo assign batch must not show snooze_all: {html}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_assign_single_open_task_delivers_ordinary_notice_and_quiet_hours_assignment_keeps_snooze_all()
 {
    let db = support::isolated_db().await;
    let hh = support::create_household(&db.pool).await;
    let owner = hh.owner();
    let masha_chat: i64 = sqlx::query_scalar("SELECT telegram_user_id FROM users WHERE id = $1")
        .bind(hh.member_id)
        .fetch_one(&db.pool)
        .await
        .expect("member telegram_user_id");
    quiet_off(&db.pool, masha_chat).await;
    set_notifications(
        &db.pool,
        hh.owner_id,
        json!({"digest_enabled": false, "quiet_hours_enabled": false}),
    )
    .await;

    let moscow = chrono_tz::Europe::Moscow;
    let day = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
    let noon = local_utc(moscow, day, 12, 0);
    let mut masha_bot = Harness::new(&db.pool, masha_chat).named("Маша");
    masha_bot.freeze_at(noon);

    // 1. Массовый assign ровно 1 открытой задачи -> обычное одиночное уведомление (не батч).
    let single_task = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "Единственная задача"),
        noon - Duration::minutes(5),
    )
    .await;
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        let res = bulk::apply(
            &mut conn,
            hh.household_id,
            &owner,
            &BulkTarget::ItemIds(vec![single_task.id]),
            None,
            &BulkOperation::Assign {
                assignee_user_id: Some(hh.member_id),
            },
            false,
            "Europe/Moscow",
            noon,
        )
        .await
        .unwrap();
        assert_eq!(res.applied_count, 1);
    }

    let stats = tick_and_deliver(&mut masha_bot, &db.pool, noon).await;
    assert_eq!(stats.delivered, 1, "{stats:?}");
    let (_, single_html) = masha_bot.latest();
    assert!(
        !single_html.contains("👤 Назначено:"),
        "single assignment must not use batch heading: {single_html}"
    );
    assert!(
        !single_html.contains("Пока были тихие часы"),
        "single assignment must not use quiet-hours heading: {single_html}"
    );
    assert!(single_html.contains("Единственная задача"), "{single_html}");

    // 2. Регрессия: отложенные тихими часами Assignment (deferred = true) сохраняют
    // заголовок «🌙 Пока были тихие часы» и кнопку «😴 Отложить все на час».
    quiet_settings(&db.pool, hh.member_id, false).await;
    let night = local_utc(moscow, day, 23, 0);
    let morning = local_utc(moscow, day + Duration::days(1), 8, 0);

    let q1 = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "Ночное назначение 1"),
        night - Duration::minutes(5),
    )
    .await;
    let q2 = create_item_at(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &owner,
        support::new_item(hh.tasks_list_id, "Ночное назначение 2"),
        night - Duration::minutes(5),
    )
    .await;
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        bulk::apply(
            &mut conn,
            hh.household_id,
            &owner,
            &BulkTarget::ItemIds(vec![q1.id, q2.id]),
            None,
            &BulkOperation::Assign {
                assignee_user_id: Some(hh.member_id),
            },
            false,
            "Europe/Moscow",
            night,
        )
        .await
        .unwrap();
    }

    // Ночной тик переносит доставки на утро с deferred = true.
    let night_stats = tick_and_deliver(&mut masha_bot, &db.pool, night).await;
    assert_eq!(night_stats.delivered, 0, "{night_stats:?}");
    let deferred_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_deliveries
         WHERE item_id = ANY($1) AND kind = 'assignment' AND deferred = true",
    )
    .bind(vec![q1.id, q2.id])
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(deferred_count, 2);

    // Утренний тик собирает сводное с заголовком «🌙 Пока были тихие часы» и кнопкой «😴 Отложить все на час».
    let morning_stats = tick_and_deliver(&mut masha_bot, &db.pool, morning).await;
    assert_eq!(morning_stats.delivered, 1, "{morning_stats:?}");
    let (_, quiet_html) = masha_bot.latest();
    assert!(
        quiet_html.contains("🌙 Пока были тихие часы"),
        "{quiet_html}"
    );
    let quiet_labels: Vec<String> = buttons(&quiet_html).into_iter().map(|(l, _)| l).collect();
    assert!(
        quiet_labels
            .iter()
            .any(|l| l.contains("😴 Отложить все на час")),
        "quiet-hours deferred assignments must keep snooze_all button: {quiet_labels:?}"
    );
}
