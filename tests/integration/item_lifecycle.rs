//! Интеграционные тесты жизненного цикла элементов.

use crate::support;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, SubsecRound, TimeZone, Utc};
use tasklerq::domain::error::DomainError;
use tasklerq::domain::models::{
    EventType, Field, ItemPatch, ItemStatus, ListKind, MonthRule, RecurrenceFreq,
};
use tasklerq::domain::recurrence::Due;
use tasklerq::storage::repositories::{events, items, lists};

fn date(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
}

fn utc(year: i32, month: u32, day: u32, hour: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, 0, 0)
        .single()
        .expect("fixed moment")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn version_conflict_returns_current_version() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Версия"),
    )
    .await;
    assert_eq!(created.version, 1);

    let mut conn = db.pool.acquire().await.expect("connection");
    let patch = ItemPatch {
        title: Some("Новое имя".into()),
        ..ItemPatch::default()
    };
    let updated = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        patch.clone(),
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("first update should win");
    assert_eq!(updated.version, 2);
    assert_eq!(updated.title, "Новое имя");

    let stale = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        patch,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect_err("stale version must fail");
    match stale {
        DomainError::Conflict { details, .. } => {
            assert_eq!(details["current_version"], 2);
            assert_eq!(details["item"]["title"], "Новое имя");
        }
        other => panic!("expected conflict, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_and_reopen_are_idempotent_and_restore_due() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let today = Utc::now().date_naive();
    let mut input = support::new_item(household.tasks_list_id, "Купить хлеб");
    input.due_date = Some(today);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("complete");
    assert_eq!(completed.status, ItemStatus::Done);
    assert!(completed.completed_at.is_some());
    assert_eq!(completed.version, 2);

    let repeated = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        None,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("repeated complete is idempotent");
    assert_eq!(repeated.version, 2);
    assert_eq!(repeated.completed_at, completed.completed_at);

    let reopened = items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(repeated.version),
        Utc::now(),
    )
    .await
    .expect("reopen");
    assert_eq!(reopened.status, ItemStatus::Open);
    assert_eq!(reopened.due_date, Some(today));
    assert!(reopened.completed_at.is_none());
    assert_eq!(reopened.version, 3);

    let repeated_reopen = items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        None,
        Utc::now(),
    )
    .await
    .expect("repeated reopen is idempotent");
    assert_eq!(repeated_reopen.version, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recurring_completion_moves_due_date_forward_once() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let today = Utc::now().date_naive();
    let weekday = today.weekday().number_from_monday() as i16;
    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_date = Some(today);
    input.recurrence = Some(support::recurrence(
        tasklerq::domain::models::RecurrenceFreq::Weekly,
        vec![weekday],
    ));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        None,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("complete recurring");
    assert_eq!(completed.status, ItemStatus::Open);
    assert!(completed.completed_at.is_some());
    assert_eq!(completed.due_date, Some(today + Duration::days(7)));
    assert_eq!(completed.version, 2);

    let repeated = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        None,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("repeated complete");
    assert_eq!(repeated.version, 2);
    assert_eq!(repeated.due_date, Some(today + Duration::days(7)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_after_reschedule_records_a_new_occurrence() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let today = date(2027, 3, 15);
    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_date = Some(today);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Daily, Vec::new()));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let first = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        utc(2027, 3, 15, 9),
    )
    .await
    .expect("first completion");
    assert_eq!(first.due_date, Some(today + Duration::days(1)));
    assert!(first.completed_at.is_some());

    // «Завтра» после выполнения уже стоит на завтрашней дате: выбор ничего не
    // меняет и версию не двигает. Это не повторное нажатие «Выполнено», а
    // отдельное действие, после которого выполнение должно записаться.
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        first.version,
        Due::AllDay(today + Duration::days(1)),
        "Europe/Moscow",
        utc(2027, 3, 15, 10),
    )
    .await
    .expect("reschedule to tomorrow");
    assert_eq!(moved.version, first.version);

    let second = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        utc(2027, 3, 15, 11),
    )
    .await
    .expect("second completion");
    assert_eq!(second.due_date, Some(today + Duration::days(2)));
    assert_eq!(second.version, moved.version + 1);

    let events = tasklerq::storage::repositories::events::for_item(
        &mut conn,
        household.household_id,
        created.id,
    )
    .await
    .expect("events");
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == EventType::Completed)
            .count(),
        2,
        "both completions are recorded"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_occurrence_keeps_the_series_anchor() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let anchor = date(2025, 11, 5);
    let mut input = support::new_item(household.tasks_list_id, "Оплатить счета");
    input.due_date = Some(anchor);
    let mut rule = support::recurrence(RecurrenceFreq::Monthly, Vec::new());
    rule.month_rule = Some(MonthRule::AnchorDay);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2025, 11, 7, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2025, 11, 7)),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule occurrence");

    assert_eq!(moved.due_date, Some(date(2025, 11, 7)));
    assert_eq!(moved.due_at, None);
    assert_eq!(moved.version, created.version + 1);
    let moved_rule = moved.recurrence.as_ref().expect("rule is kept");
    assert_eq!(moved_rule.freq, RecurrenceFreq::Monthly);
    assert_eq!(moved_rule.month_rule, Some(MonthRule::AnchorDay));
    assert_eq!(moved_rule.anchor_date, anchor, "the series anchor is kept");

    let history = tasklerq::storage::repositories::events::for_item(
        &mut conn,
        household.household_id,
        created.id,
    )
    .await
    .expect("events");
    let updated: Vec<_> = history
        .iter()
        .filter(|event| event.event_type == EventType::Updated)
        .collect();
    assert_eq!(updated.len(), 1);
    assert_eq!(
        updated[0].payload["before"]["due_date"],
        serde_json::json!("2025-11-05")
    );
    assert_eq!(
        updated[0].payload["after"]["due_date"],
        serde_json::json!("2025-11-07")
    );

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete rescheduled occurrence");
    assert_eq!(completed.due_date, Some(date(2025, 12, 5)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_occurrence_past_the_next_occurrence_stays_on_the_rule() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.tasks_list_id, "Вынести мусор");
    input.due_date = Some(date(2025, 11, 4));
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2025, 11, 12, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2025, 11, 12)),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("move past the next occurrence");
    assert_eq!(moved.due_date, Some(date(2025, 11, 12)));
    assert_eq!(
        moved.recurrence.as_ref().expect("rule").anchor_date,
        date(2025, 11, 4)
    );

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete on the new date");
    assert_eq!(
        completed.due_date,
        Some(date(2025, 11, 18)),
        "the next occurrence is the Tuesday after the moved date"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_occurrence_matches_update_without_recurrence() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let old_due = date(2025, 11, 5);
    let new_due = date(2025, 11, 7);
    let mut left = support::new_item(household.tasks_list_id, "Одинаковая задача");
    left.due_date = Some(old_due);
    let left = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        left,
    )
    .await;
    let mut right = support::new_item(household.tasks_list_id, "Одинаковая задача");
    right.due_date = Some(old_due);
    let right = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        right,
    )
    .await;

    let now = utc(2025, 11, 6, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    // Позиция в списке зависит от порядка создания, а не от переноса срока.
    sqlx::query("UPDATE items SET position = 0 WHERE id = ANY($1)")
        .bind(vec![left.id, right.id])
        .execute(&mut *conn)
        .await
        .expect("align positions");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        left.id,
        left.version,
        Due::AllDay(new_due),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule");
    let updated = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        right.id,
        right.version,
        ItemPatch {
            due_date: Field::Value(new_due),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect("update");

    assert_eq!(moved.due_at, updated.due_at);
    assert_eq!(moved.due_date, updated.due_date);
    assert_eq!(moved.version, updated.version);
    assert_eq!(moved.status, updated.status);
    assert_eq!(moved.recurrence, updated.recurrence);

    let moved_event = tasklerq::storage::repositories::events::for_item(
        &mut conn,
        household.household_id,
        left.id,
    )
    .await
    .expect("moved events")
    .into_iter()
    .find(|event| event.event_type == EventType::Updated)
    .expect("moved event");
    let updated_event = tasklerq::storage::repositories::events::for_item(
        &mut conn,
        household.household_id,
        right.id,
    )
    .await
    .expect("updated events")
    .into_iter()
    .find(|event| event.event_type == EventType::Updated)
    .expect("updated event");

    let normalize = |mut payload: serde_json::Value| {
        for key in ["before", "after"] {
            let item = payload[key].as_object_mut().expect("item snapshot");
            item.insert("id".into(), serde_json::Value::Null);
            item.insert("created_at".into(), serde_json::Value::Null);
            item.insert("updated_at".into(), serde_json::Value::Null);
        }
        payload
    };
    assert_eq!(
        normalize(moved_event.payload),
        normalize(updated_event.payload),
        "rescheduling a task without recurrence writes the same event as update"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_occurrence_rejects_a_stale_version() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.tasks_list_id, "Версия переноса");
    input.due_date = Some(date(2025, 11, 5));
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Monthly, Vec::new()));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let error = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version + 1,
        Due::AllDay(date(2025, 11, 7)),
        "Europe/Moscow",
        utc(2025, 11, 6, 12),
    )
    .await
    .expect_err("stale version must fail");
    match error {
        DomainError::Conflict { details, .. } => {
            assert_eq!(details["current_version"], created.version);
            assert_eq!(details["item"]["title"], "Версия переноса");
        }
        other => panic!("expected conflict, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_occurrence_does_not_normalize_last_day() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.tasks_list_id, "Отчёт за месяц");
    input.due_date = Some(date(2025, 10, 31));
    let mut rule = support::recurrence(RecurrenceFreq::Monthly, Vec::new());
    rule.month_rule = Some(MonthRule::LastDay);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2025, 11, 7, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2025, 11, 7)),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule last-day occurrence");
    assert_eq!(
        moved.due_date,
        Some(date(2025, 11, 7)),
        "the moved due date is not normalized to the month end"
    );
    assert_eq!(
        moved.recurrence.as_ref().expect("rule").month_rule,
        Some(MonthRule::LastDay)
    );

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");
    assert_eq!(completed.due_date, Some(date(2025, 11, 30)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editing_another_field_keeps_a_last_day_occurrence_moved_forward() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let anchor = date(2026, 1, 31);
    let mut input = support::new_item(household.tasks_list_id, "Отчёт за месяц");
    input.due_date = Some(anchor);
    let mut rule = support::recurrence(RecurrenceFreq::Monthly, Vec::new());
    rule.month_rule = Some(MonthRule::LastDay);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 2, 7)),
        "Europe/Moscow",
        utc(2026, 2, 7, 12),
    )
    .await
    .expect("move the occurrence forward");
    assert_eq!(moved.due_date, Some(date(2026, 2, 7)));

    let edited = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        moved.version,
        ItemPatch {
            notes: Field::Value("только заметка".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        utc(2026, 2, 7, 13),
    )
    .await
    .expect("edit another field");
    assert_eq!(
        edited.due_date,
        Some(date(2026, 2, 7)),
        "editing notes must not normalize the moved due to the month end"
    );
    let rule = edited.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, Some(anchor));
    assert_eq!(rule.month_rule, Some(MonthRule::LastDay));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editing_another_field_keeps_a_last_day_occurrence_moved_back() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let anchor = date(2026, 1, 31);
    let mut input = support::new_item(household.tasks_list_id, "Отчёт за месяц");
    input.due_date = Some(anchor);
    let mut rule = support::recurrence(RecurrenceFreq::Monthly, Vec::new());
    rule.month_rule = Some(MonthRule::LastDay);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 1, 20)),
        "Europe/Moscow",
        utc(2026, 1, 20, 12),
    )
    .await
    .expect("move the occurrence back");
    assert_eq!(moved.due_date, Some(date(2026, 1, 20)));

    let edited = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        moved.version,
        ItemPatch {
            title: Some("Отчёт за январь".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        utc(2026, 1, 20, 13),
    )
    .await
    .expect("edit the title");
    assert_eq!(
        edited.due_date,
        Some(date(2026, 1, 20)),
        "editing the title must keep the moved due"
    );
    assert_eq!(
        edited.recurrence.as_ref().expect("rule").occurrence_date,
        Some(anchor)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changing_the_due_of_a_last_day_series_still_normalizes() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.tasks_list_id, "Отчёт за месяц");
    input.due_date = Some(date(2026, 1, 31));
    let mut rule = support::recurrence(RecurrenceFreq::Monthly, Vec::new());
    rule.month_rule = Some(MonthRule::LastDay);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let changed = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        ItemPatch {
            due_date: Field::Value(date(2026, 2, 10)),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        utc(2026, 2, 10, 12),
    )
    .await
    .expect("change the due");
    assert_eq!(
        changed.due_date,
        Some(date(2026, 2, 28)),
        "a real due change is still normalized to the last day"
    );
    assert_eq!(
        changed.recurrence.as_ref().expect("rule").occurrence_date,
        None
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_a_last_day_event_keeps_its_length() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.events_list_id, "Отчётный период");
    input.due_date = Some(date(2026, 1, 31));
    input.end_date = Some(date(2026, 2, 2));
    let mut rule = support::recurrence(RecurrenceFreq::Monthly, Vec::new());
    rule.month_rule = Some(MonthRule::LastDay);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let changed = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        ItemPatch {
            due_date: Field::Value(date(2026, 2, 10)),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        utc(2026, 2, 10, 12),
    )
    .await
    .expect("move the last-day event");

    assert_eq!(
        changed.due_date,
        Some(date(2026, 2, 28)),
        "the new start is normalized to the last day"
    );
    assert_eq!(
        changed.end_date,
        Some(date(2026, 3, 2)),
        "the length is kept from the normalized start"
    );
    assert_eq!(changed.version, created.version + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changing_only_the_month_rule_keeps_the_event_length() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.events_list_id, "Отчётный период");
    input.due_date = Some(date(2026, 1, 15));
    input.end_date = Some(date(2026, 1, 17));
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Monthly, Vec::new()));
    let created = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut rule = support::recurrence(RecurrenceFreq::Monthly, Vec::new());
    rule.month_rule = Some(MonthRule::LastDay);
    let mut conn = db.pool.acquire().await.expect("connection");
    let changed = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        ItemPatch {
            recurrence: Field::Value(rule),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        utc(2026, 2, 10, 12),
    )
    .await
    .expect("change only the month rule");

    assert_eq!(
        changed.due_date,
        Some(date(2026, 1, 31)),
        "the last-day rule moves the start without a due patch"
    );
    assert_eq!(
        changed.end_date,
        Some(date(2026, 2, 2)),
        "the end follows the normalized start and keeps the length"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_occurrence_earlier_than_its_slot_keeps_the_slot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let anchor = date(2026, 11, 10);
    let mut input = support::new_item(household.tasks_list_id, "Вынести мусор");
    input.due_date = Some(anchor);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2026, 11, 6, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 11, 6)),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule earlier than the slot");
    assert_eq!(moved.due_date, Some(date(2026, 11, 6)));
    let moved_rule = moved.recurrence.as_ref().expect("rule");
    assert_eq!(moved_rule.occurrence_date, Some(anchor));
    assert_eq!(moved_rule.anchor_date, anchor);

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete before the slot");
    assert_eq!(completed.due_date, Some(date(2026, 11, 17)));
    assert_eq!(
        completed.recurrence.as_ref().expect("rule").occurrence_date,
        None,
        "completion clears the slot"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_occurrence_of_an_overdue_slot_moves_to_today() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let anchor = date(2026, 11, 3);
    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_date = Some(anchor);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2026, 11, 6, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 11, 6)),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule overdue occurrence");
    assert_eq!(
        moved.recurrence.as_ref().expect("rule").occurrence_date,
        Some(anchor)
    );

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete overdue occurrence");
    assert_eq!(completed.due_date, Some(date(2026, 11, 10)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_reschedule_keeps_the_first_slot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let anchor = date(2026, 11, 10);
    let mut input = support::new_item(household.tasks_list_id, "Проверить почту");
    input.due_date = Some(anchor);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let first = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 11, 6)),
        "Europe/Moscow",
        utc(2026, 11, 6, 12),
    )
    .await
    .expect("first reschedule");
    assert_eq!(
        first.recurrence.as_ref().expect("rule").occurrence_date,
        Some(anchor)
    );

    let second = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        first.version,
        Due::AllDay(date(2026, 11, 3)),
        "Europe/Moscow",
        utc(2026, 11, 3, 12),
    )
    .await
    .expect("second reschedule");
    assert_eq!(second.due_date, Some(date(2026, 11, 3)));
    assert_eq!(
        second.recurrence.as_ref().expect("rule").occurrence_date,
        Some(anchor)
    );

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(second.version),
        "Europe/Moscow",
        utc(2026, 11, 3, 12),
    )
    .await
    .expect("complete after repeated reschedule");
    assert_eq!(completed.due_date, Some(date(2026, 11, 17)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_with_a_new_time_keeps_the_series_time() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let original = Utc
        .with_ymd_and_hms(2026, 11, 10, 6, 0, 0)
        .single()
        .expect("time");
    let moved_to = Utc
        .with_ymd_and_hms(2026, 11, 12, 9, 0, 0)
        .single()
        .expect("time");
    let mut input = support::new_item(household.tasks_list_id, "Встреча");
    input.due_at = Some(original);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2026, 11, 10, 7);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::Timed(moved_to),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule to a new time");
    assert_eq!(moved.due_at, Some(moved_to));
    let rule = moved.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, Some(date(2026, 11, 10)));
    assert_eq!(
        rule.occurrence_time,
        NaiveTime::from_hms_opt(9, 0, 0),
        "the slot remembers the original local time"
    );

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        utc(2026, 11, 12, 10),
    )
    .await
    .expect("complete the moved occurrence");
    assert_eq!(
        completed.due_at,
        Some(
            Utc.with_ymd_and_hms(2026, 11, 17, 6, 0, 0)
                .single()
                .expect("time")
        ),
        "the next occurrence keeps the series time, not the moved time"
    );
    assert_eq!(completed.due_date, None);
    let rule = completed.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, None);
    assert_eq!(rule.occurrence_time, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_to_another_time_on_the_same_day_keeps_the_series_time() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let original = Utc
        .with_ymd_and_hms(2026, 11, 10, 6, 0, 0)
        .single()
        .expect("time");
    let moved_to = Utc
        .with_ymd_and_hms(2026, 11, 10, 9, 0, 0)
        .single()
        .expect("time");
    let mut input = support::new_item(household.tasks_list_id, "Встреча");
    input.due_at = Some(original);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::Timed(moved_to),
        "Europe/Moscow",
        utc(2026, 11, 10, 7),
    )
    .await
    .expect("reschedule to another time on the same day");
    let rule = moved.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, Some(date(2026, 11, 10)));
    assert_eq!(rule.occurrence_time, NaiveTime::from_hms_opt(9, 0, 0));

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        utc(2026, 11, 10, 10),
    )
    .await
    .expect("complete the moved occurrence");
    assert_eq!(
        completed.due_at,
        Some(
            Utc.with_ymd_and_hms(2026, 11, 17, 6, 0, 0)
                .single()
                .expect("time")
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_to_an_all_day_due_keeps_the_series_time() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let original = Utc
        .with_ymd_and_hms(2026, 11, 10, 6, 0, 0)
        .single()
        .expect("time");
    let mut input = support::new_item(household.tasks_list_id, "Встреча");
    input.due_at = Some(original);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 11, 12)),
        "Europe/Moscow",
        utc(2026, 11, 10, 7),
    )
    .await
    .expect("reschedule to an all-day due");
    assert_eq!(moved.due_date, Some(date(2026, 11, 12)));
    assert_eq!(moved.due_at, None);
    let rule = moved.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, Some(date(2026, 11, 10)));
    assert_eq!(rule.occurrence_time, NaiveTime::from_hms_opt(9, 0, 0));

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        utc(2026, 11, 12, 10),
    )
    .await
    .expect("complete the all-day moved occurrence");
    assert_eq!(
        completed.due_at,
        Some(
            Utc.with_ymd_and_hms(2026, 11, 17, 6, 0, 0)
                .single()
                .expect("time")
        ),
        "the series returns to its timed due"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_an_all_day_series_to_a_timed_due_keeps_it_all_day() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.tasks_list_id, "Вынести мусор");
    input.due_date = Some(date(2026, 11, 10));
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::Timed(
            Utc.with_ymd_and_hms(2026, 11, 12, 9, 0, 0)
                .single()
                .expect("time"),
        ),
        "Europe/Moscow",
        utc(2026, 11, 10, 7),
    )
    .await
    .expect("reschedule an all-day series");
    let rule = moved.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, Some(date(2026, 11, 10)));
    assert_eq!(rule.occurrence_time, None);

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        utc(2026, 11, 12, 10),
    )
    .await
    .expect("complete the moved all-day series");
    assert_eq!(completed.due_date, Some(date(2026, 11, 17)));
    assert_eq!(completed.due_at, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_back_to_the_original_time_clears_the_slot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let original = Utc
        .with_ymd_and_hms(2026, 11, 10, 6, 0, 0)
        .single()
        .expect("time");
    let moved_to = Utc
        .with_ymd_and_hms(2026, 11, 12, 9, 0, 0)
        .single()
        .expect("time");
    let mut input = support::new_item(household.tasks_list_id, "Встреча");
    input.due_at = Some(original);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::Timed(moved_to),
        "Europe/Moscow",
        utc(2026, 11, 10, 7),
    )
    .await
    .expect("move away from the slot");

    let returned = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        moved.version,
        Due::Timed(original),
        "Europe/Moscow",
        utc(2026, 11, 12, 10),
    )
    .await
    .expect("move back to the original date and time");
    assert_eq!(returned.due_at, Some(original));
    let rule = returned.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, None);
    assert_eq!(rule.occurrence_time, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_reschedule_keeps_the_series_time() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let original = Utc
        .with_ymd_and_hms(2026, 11, 10, 6, 0, 0)
        .single()
        .expect("time");
    let mut input = support::new_item(household.tasks_list_id, "Встреча");
    input.due_at = Some(original);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let first = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::Timed(
            Utc.with_ymd_and_hms(2026, 11, 12, 9, 0, 0)
                .single()
                .expect("time"),
        ),
        "Europe/Moscow",
        utc(2026, 11, 10, 7),
    )
    .await
    .expect("first reschedule");

    let second = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        first.version,
        Due::Timed(
            Utc.with_ymd_and_hms(2026, 11, 19, 12, 0, 0)
                .single()
                .expect("time"),
        ),
        "Europe/Moscow",
        utc(2026, 11, 12, 10),
    )
    .await
    .expect("second reschedule");
    let rule = second.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, Some(date(2026, 11, 10)));
    assert_eq!(
        rule.occurrence_time,
        NaiveTime::from_hms_opt(9, 0, 0),
        "a repeated reschedule does not change the slot time"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_after_reschedule_restores_the_series_time() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let original = Utc
        .with_ymd_and_hms(2026, 11, 10, 6, 0, 0)
        .single()
        .expect("time");
    let mut input = support::new_item(household.tasks_list_id, "Встреча");
    input.due_at = Some(original);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let first = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::Timed(
            Utc.with_ymd_and_hms(2026, 11, 6, 6, 0, 0)
                .single()
                .expect("time"),
        ),
        "Europe/Moscow",
        utc(2027, 1, 1, 12),
    )
    .await
    .expect("first reschedule");
    let second = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        first.version,
        Due::Timed(
            Utc.with_ymd_and_hms(2026, 11, 3, 6, 0, 0)
                .single()
                .expect("time"),
        ),
        "Europe/Moscow",
        utc(2027, 1, 1, 13),
    )
    .await
    .expect("second reschedule");

    let restored = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        utc(2027, 1, 1, 13),
    )
    .await
    .expect("undo the second reschedule");
    assert_eq!(
        restored.due_at,
        Some(
            Utc.with_ymd_and_hms(2026, 11, 6, 6, 0, 0)
                .single()
                .expect("time")
        )
    );
    let rule = restored.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, Some(date(2026, 11, 10)));
    assert_eq!(rule.occurrence_time, NaiveTime::from_hms_opt(9, 0, 0));
    assert_eq!(
        second.due_at,
        Some(
            Utc.with_ymd_and_hms(2026, 11, 3, 6, 0, 0)
                .single()
                .expect("time")
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reschedule_back_to_the_slot_clears_it() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let anchor = date(2026, 11, 10);
    let mut input = support::new_item(household.tasks_list_id, "Оплатить счета");
    input.due_date = Some(anchor);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2026, 11, 6, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 11, 6)),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("move away from the slot");
    assert_eq!(
        moved.recurrence.as_ref().expect("rule").occurrence_date,
        Some(anchor)
    );

    let returned = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        moved.version,
        Due::AllDay(anchor),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("move back to the slot");
    assert_eq!(returned.due_date, Some(anchor));
    assert_eq!(
        returned.recurrence.as_ref().expect("rule").occurrence_date,
        None,
        "returning to the slot clears it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_due_clears_the_slot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let anchor = date(2026, 11, 10);
    let mut input = support::new_item(household.tasks_list_id, "Сдать отчёт");
    input.due_date = Some(anchor);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2026, 11, 6, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 11, 6)),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule occurrence");
    assert_eq!(
        moved.recurrence.as_ref().expect("rule").occurrence_date,
        Some(anchor)
    );

    let updated = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        moved.version,
        ItemPatch {
            due_date: Field::Value(date(2026, 11, 7)),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect("update due");
    assert_eq!(
        updated.recurrence.as_ref().expect("rule").occurrence_date,
        None
    );
    assert_eq!(
        updated.recurrence.as_ref().expect("rule").anchor_date,
        date(2026, 11, 7),
        "a real due change reanchors the series"
    );
    assert!(updated.version > moved.version);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_recurrence_without_a_new_due_clears_the_slot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let anchor = date(2026, 11, 10);
    let mut input = support::new_item(household.tasks_list_id, "Проверить почту");
    input.due_date = Some(anchor);
    let mut rule = support::recurrence(RecurrenceFreq::Weekly, vec![2]);
    rule.anchor_date = Some(anchor);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2026, 11, 6, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 11, 6)),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule occurrence");
    assert_eq!(
        moved.recurrence.as_ref().expect("rule").occurrence_date,
        Some(anchor)
    );

    let mut changed = support::recurrence(RecurrenceFreq::Weekly, vec![3]);
    changed.anchor_date = Some(anchor);
    let updated = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        moved.version,
        ItemPatch {
            recurrence: Field::Value(changed),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect("patch the rule without changing the due date");
    assert_eq!(updated.due_date, Some(date(2026, 11, 6)));
    assert_eq!(
        updated.recurrence.as_ref().expect("rule").occurrence_date,
        None,
        "a patched rule with other weekdays clears the slot"
    );
    assert!(updated.version > moved.version);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_repeating_the_current_due_keeps_the_slot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let anchor = date(2026, 11, 3);
    let slot = date(2026, 11, 10);
    let moved_to = date(2026, 11, 6);
    let mut input = support::new_item(household.tasks_list_id, "Проверить почту");
    input.due_date = Some(slot);
    let mut rule = support::recurrence(RecurrenceFreq::Weekly, vec![2]);
    rule.anchor_date = Some(anchor);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2026, 11, 6, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(moved_to),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule occurrence");
    assert_eq!(
        moved.recurrence.as_ref().expect("rule").occurrence_date,
        Some(slot)
    );
    assert_eq!(moved.recurrence.as_ref().expect("rule").anchor_date, anchor);

    let updated = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        moved.version,
        ItemPatch {
            due_date: Field::Value(moved_to),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect("repeat the current due");
    assert_eq!(updated.version, moved.version);
    assert_eq!(updated.due_date, Some(moved_to));
    let rule = updated.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, Some(slot));
    assert_eq!(rule.anchor_date, anchor);

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        updated.id,
        Some(updated.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete after a repeated due");
    assert_eq!(completed.due_date, Some(date(2026, 11, 17)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_repeating_the_current_rule_keeps_the_slot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let anchor = date(2026, 11, 3);
    let slot = date(2026, 11, 10);
    let moved_to = date(2026, 11, 6);
    let mut input = support::new_item(household.tasks_list_id, "Проверить почту");
    input.due_date = Some(slot);
    let mut rule = support::recurrence(RecurrenceFreq::Weekly, vec![2]);
    rule.anchor_date = Some(anchor);
    input.recurrence = Some(rule.clone());
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2026, 11, 6, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(moved_to),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reschedule occurrence");
    assert_eq!(
        moved.recurrence.as_ref().expect("rule").occurrence_date,
        Some(slot)
    );

    let updated = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        moved.version,
        ItemPatch {
            recurrence: Field::Value(rule),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect("repeat the current rule");
    assert_eq!(updated.version, moved.version);
    assert_eq!(updated.due_date, Some(moved_to));
    let rule = updated.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, Some(slot));
    assert_eq!(rule.anchor_date, anchor);

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        updated.id,
        Some(updated.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete after a repeated rule");
    assert_eq!(completed.due_date, Some(date(2026, 11, 17)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_after_reschedule_restores_the_previous_due_and_slot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let anchor = date(2026, 11, 10);
    let mut input = support::new_item(household.tasks_list_id, "Позвонить врачу");
    input.due_date = Some(anchor);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let first = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 11, 6)),
        "Europe/Moscow",
        utc(2027, 1, 1, 12),
    )
    .await
    .expect("first reschedule");

    let now = utc(2027, 1, 1, 13);
    let second = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        first.version,
        Due::AllDay(date(2026, 11, 3)),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("second reschedule");
    assert_eq!(
        second.recurrence.as_ref().expect("rule").occurrence_date,
        Some(anchor)
    );

    let restored = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        now,
    )
    .await
    .expect("undo reschedule");
    assert_eq!(restored.due_date, Some(date(2026, 11, 6)));
    assert_eq!(
        restored.recurrence.as_ref().expect("rule").occurrence_date,
        Some(anchor),
        "the slot from payload.before is restored"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_snapshot_without_occurrence_date_parses() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.tasks_list_id, "Старый снимок");
    input.due_date = Some(date(2026, 11, 10));
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let event = tasklerq::storage::repositories::events::for_item(
        &mut conn,
        household.household_id,
        created.id,
    )
    .await
    .expect("events")
    .into_iter()
    .find(|event| event.event_type == EventType::Created)
    .expect("created event");
    let mut snapshot = event.payload["after"].clone();
    snapshot["recurrence"]
        .as_object_mut()
        .expect("recurrence object")
        .remove("occurrence_date");

    let parsed: tasklerq::domain::models::Item =
        serde_json::from_value(snapshot).expect("old event snapshot parses");
    assert_eq!(
        parsed.recurrence.expect("rule").occurrence_date,
        None,
        "a snapshot without the field gets no slot"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopen_restores_the_occurrence_slot_from_the_completion_snapshot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let slot = date(2026, 11, 10);
    let mut input = support::new_item(household.tasks_list_id, "Вынести мусор");
    input.due_date = Some(slot);
    let mut rule = support::recurrence(RecurrenceFreq::Weekly, vec![2]);
    rule.until = Some(slot);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2026, 11, 6, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 11, 6)),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("move the last occurrence");
    assert_eq!(
        moved.recurrence.as_ref().expect("rule").occurrence_date,
        Some(slot)
    );

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete the last occurrence");
    assert_eq!(completed.status, ItemStatus::Done);
    assert_eq!(completed.due_date, Some(date(2026, 11, 6)));

    let reopened = items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(completed.version),
        utc(2026, 11, 6, 13),
    )
    .await
    .expect("reopen");
    assert_eq!(reopened.status, ItemStatus::Open);
    assert_eq!(reopened.due_date, Some(date(2026, 11, 6)));
    assert_eq!(
        reopened.recurrence.as_ref().expect("rule").occurrence_date,
        Some(slot),
        "the slot from payload.before is restored"
    );

    let repeated = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(reopened.version),
        "Europe/Moscow",
        utc(2026, 11, 6, 14),
    )
    .await
    .expect("complete again");
    assert_eq!(
        repeated.due_date,
        Some(date(2026, 11, 6)),
        "the restored slot prevents the next due date from landing on 10 November"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopen_restores_the_time_slot_from_the_completion_snapshot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let slot = date(2026, 11, 10);
    let series_at = Utc
        .with_ymd_and_hms(2026, 11, 10, 6, 0, 0)
        .single()
        .expect("time");
    let moved_to = Utc
        .with_ymd_and_hms(2026, 11, 6, 9, 0, 0)
        .single()
        .expect("time");
    let mut input = support::new_item(household.tasks_list_id, "Встреча");
    input.due_at = Some(series_at);
    let mut rule = support::recurrence(RecurrenceFreq::Weekly, vec![2]);
    rule.until = Some(slot);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2026, 11, 6, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::Timed(moved_to),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("move the last occurrence");
    let moved_rule = moved.recurrence.as_ref().expect("rule");
    assert_eq!(moved_rule.occurrence_date, Some(slot));
    assert_eq!(moved_rule.occurrence_time, NaiveTime::from_hms_opt(9, 0, 0));

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete the last occurrence");
    assert_eq!(completed.status, ItemStatus::Done);
    assert_eq!(completed.due_at, Some(moved_to));
    assert_eq!(
        completed.recurrence.as_ref().expect("rule").occurrence_time,
        None,
        "completion clears the slot"
    );

    let reopened = items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(completed.version),
        utc(2026, 11, 6, 13),
    )
    .await
    .expect("reopen");
    assert_eq!(reopened.status, ItemStatus::Open);
    assert_eq!(reopened.due_at, Some(moved_to));
    let rule = reopened.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, Some(slot));
    assert_eq!(
        rule.occurrence_time,
        NaiveTime::from_hms_opt(9, 0, 0),
        "the series time is restored together with the slot date"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopen_does_not_restore_the_slot_after_the_rule_was_removed() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let slot = date(2026, 11, 10);
    let mut input = support::new_item(household.tasks_list_id, "Вынести мусор");
    input.due_date = Some(slot);
    let mut rule = support::recurrence(RecurrenceFreq::Weekly, vec![2]);
    rule.until = Some(slot);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2026, 11, 6, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 11, 6)),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("move the last occurrence");
    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete the last occurrence");
    assert_eq!(completed.status, ItemStatus::Done);

    let without_rule = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completed.version,
        ItemPatch {
            recurrence: Field::Null,
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        utc(2026, 11, 6, 13),
    )
    .await
    .expect("remove the rule from a completed task");
    assert!(without_rule.recurrence.is_none());

    let reopened = items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(without_rule.version),
        utc(2026, 11, 6, 14),
    )
    .await
    .expect("reopen must not write a slot without a rule");
    assert_eq!(reopened.status, ItemStatus::Open);
    assert_eq!(reopened.due_date, Some(date(2026, 11, 6)));
    assert!(reopened.recurrence.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopen_does_not_restore_a_slot_of_a_changed_rule() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let slot = date(2026, 11, 10);
    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_date = Some(slot);
    let mut rule = support::recurrence(RecurrenceFreq::Weekly, vec![2]);
    rule.until = Some(slot);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let now = utc(2026, 11, 6, 12);
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2026, 11, 6)),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("move the last occurrence");
    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete the last occurrence");

    let changed = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completed.version,
        ItemPatch {
            recurrence: Field::Value(support::recurrence(RecurrenceFreq::Weekly, vec![3])),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        utc(2026, 11, 6, 13),
    )
    .await
    .expect("change the rule after completion");
    assert_eq!(
        changed.recurrence.as_ref().expect("rule").occurrence_date,
        None
    );

    let reopened = items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(changed.version),
        utc(2026, 11, 6, 14),
    )
    .await
    .expect("reopen");
    assert_eq!(reopened.status, ItemStatus::Open);
    assert_eq!(reopened.due_date, Some(date(2026, 11, 6)));
    assert_eq!(
        reopened.recurrence.as_ref().expect("rule").occurrence_date,
        None,
        "the old slot does not belong to the new rule"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_restores_the_previous_event_end() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = utc(2026, 11, 10, 9);
    let end = utc(2026, 11, 10, 11);
    let mut input = support::new_item(household.events_list_id, "Совещание");
    input.due_at = Some(start);
    input.end_at = Some(end);
    let created = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let new_end = utc(2026, 11, 10, 12);
    let edited = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        ItemPatch {
            end_at: Field::Value(new_end),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("move end");
    assert_eq!(edited.end_at, Some(new_end));

    let undone = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Utc::now(),
    )
    .await
    .expect("undo end change");
    assert_eq!(undone.due_at, Some(start));
    assert_eq!(undone.end_at, Some(end));
    assert_eq!(undone.end_date, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn soft_delete_is_reverted_by_undo() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Удалить меня"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let deleted = items::soft_delete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Utc::now(),
    )
    .await
    .expect("soft delete");
    assert!(deleted.deleted_at.is_some());
    assert_eq!(deleted.version, 2);
    assert!(matches!(
        items::get(&mut conn, household.household_id, created.id).await,
        Err(DomainError::NotFound)
    ));

    let undone = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Utc::now(),
    )
    .await
    .expect("undo delete");
    assert!(undone.deleted_at.is_none());
    assert_eq!(undone.version, deleted.version + 1);
    assert_eq!(undone.title, "Удалить меня");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_creation_soft_deletes_item() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Случайная запись"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let undone = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Utc::now(),
    )
    .await
    .expect("undo create");
    assert!(undone.deleted_at.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_complete_and_edit_restore_previous_state() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let today = Utc::now().date_naive();
    let mut input = support::new_item(household.tasks_list_id, "Исходное название");
    input.due_date = Some(today);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let edited = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        ItemPatch {
            title: Some("Изменённое название".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("edit");
    assert_eq!(edited.title, "Изменённое название");

    let undone_edit = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Utc::now(),
    )
    .await
    .expect("undo edit");
    assert_eq!(undone_edit.title, "Исходное название");
    assert_eq!(undone_edit.version, edited.version + 1);

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        None,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("complete");
    assert_eq!(completed.status, ItemStatus::Done);

    let undone_complete = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Utc::now(),
    )
    .await
    .expect("undo complete");
    assert_eq!(undone_complete.status, ItemStatus::Open);
    assert!(undone_complete.completed_at.is_none());
    assert_eq!(undone_complete.due_date, Some(today));
    assert_eq!(undone_complete.version, completed.version + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_undo_does_not_roll_back_an_earlier_action() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Одна отмена"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        None,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("complete");
    let undone = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Utc::now(),
    )
    .await
    .expect("first undo");
    assert_eq!(undone.status, ItemStatus::Open);

    let second = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Utc::now(),
    )
    .await
    .expect_err("second undo must not revert the create");
    assert!(matches!(second, DomainError::Conflict { .. }));
    let current = items::get(&mut conn, household.household_id, created.id)
        .await
        .expect("item stays");
    assert_eq!(current.status, ItemStatus::Open);
    assert!(current.deleted_at.is_none());
    assert_eq!(current.version, completed.version + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_undo_window_is_rejected() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Поздно отменять"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let error = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Utc::now() + Duration::minutes(items::UNDO_WINDOW_MINUTES + 1),
    )
    .await
    .expect_err("undo window must expire");
    match error {
        DomainError::Conflict { message, details } => {
            assert!(message.contains("undo window"));
            assert!(details["event_id"].is_string());
        }
        other => panic!("expected conflict, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn member_cannot_delete_owner_item_and_foreign_household_is_hidden() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Чужая задача"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    assert!(matches!(
        items::soft_delete(
            &mut conn,
            household.household_id,
            &household.member(),
            created.id,
            Utc::now(),
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(matches!(
        items::get(&mut conn, foreign.household_id, created.id).await,
        Err(DomainError::NotFound)
    ));
    assert!(matches!(
        items::soft_delete(
            &mut conn,
            foreign.household_id,
            &foreign.owner(),
            created.id,
            Utc::now(),
        )
        .await,
        Err(DomainError::NotFound)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_rejects_stale_event_after_list_deletion() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    // Дополнительный список, который можно удалить целиком.
    let list = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Checklist,
        "Временный",
        Utc::now(),
    )
    .await
    .expect("list");

    let created = support::create_item(
        &db.pool,
        &household,
        list.id,
        &household.owner(),
        support::new_item(list.id, "Пропадёт со списком"),
    )
    .await;
    let edited = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        ItemPatch {
            title: Some("Изменённая".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("edit");
    assert_eq!(edited.version, 2);

    // Удаление списка мягко удаляет элементы и поднимает version, не записывая
    // событий: последнее событие элемента устаревает.
    lists::delete(&mut conn, household.household_id, list.id, true, Utc::now())
        .await
        .expect("delete list");

    let error = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Utc::now(),
    )
    .await
    .expect_err("undo must not resurrect an item in a deleted list");
    assert!(matches!(error, DomainError::Conflict { .. }));

    // Элемент остаётся удалённым вместе со списком.
    assert!(matches!(
        items::get(&mut conn, household.household_id, created.id).await,
        Err(DomainError::NotFound)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_is_limited_to_the_actor_or_the_owner() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let by_owner = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Создал владелец"),
    )
    .await;
    let by_member = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.member(),
        support::new_item(household.tasks_list_id, "Создал участник"),
    )
    .await;

    // Участник не может отменить чужое действие, и элемент остаётся на месте.
    assert!(matches!(
        items::undo_last(
            &mut conn,
            household.household_id,
            &household.member(),
            by_owner.id,
            Utc::now(),
        )
        .await,
        Err(DomainError::Forbidden(_))
    ));
    assert!(
        items::get(&mut conn, household.household_id, by_owner.id)
            .await
            .is_ok()
    );

    // Автор отменяет собственное действие.
    let undone = items::undo_last(
        &mut conn,
        household.household_id,
        &household.member(),
        by_member.id,
        Utc::now(),
    )
    .await
    .expect("actor can undo own action");
    assert!(undone.deleted_at.is_some());

    // Владелец может отменить действие участника.
    let by_member_again = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.member(),
        support::new_item(household.tasks_list_id, "Ещё от участника"),
    )
    .await;
    let undone = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        by_member_again.id,
        Utc::now(),
    )
    .await
    .expect("owner can undo any action");
    assert!(undone.deleted_at.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn assignee_must_belong_to_the_household() {
    use axum::http::{Method, StatusCode};
    use serde_json::json;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Назначение"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    for stranger in [foreign.owner_id, foreign.member_id, uuid::Uuid::now_v7()] {
        let result = items::update(
            &mut conn,
            household.household_id,
            &household.owner(),
            item.id,
            item.version,
            ItemPatch {
                assignee_user_id: tasklerq::domain::models::Field::Value(stranger),
                ..ItemPatch::default()
            },
            "Europe/Moscow",
            Utc::now(),
        )
        .await;
        assert!(
            matches!(result, Err(DomainError::Validation(_))),
            "update must reject assignee {stranger}, got {result:?}"
        );
    }

    let token = support::issue_token(&db.pool, household.household_id, &["ha:write"]).await;
    let app = support::app(&db.pool);
    let (status, _) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({"title": "Чужому", "assignee_user_id": foreign.owner_id})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Свой участник по-прежнему назначается.
    let assigned = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        ItemPatch {
            assignee_user_id: tasklerq::domain::models::Field::Value(household.member_id),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("own member can be assigned");
    assert_eq!(assigned.assignee_user_id, Some(household.member_id));
}

/// Записи выполнений списка с начала суток до `now`.
async fn completions(
    conn: &mut sqlx::PgConnection,
    household: &support::TestHousehold,
    since: chrono::DateTime<Utc>,
) -> Vec<items::completions::Completion> {
    items::completions::for_list_since(conn, household.household_id, household.tasks_list_id, since)
        .await
        .expect("completions")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undone_completion_is_not_listed() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Вынести мусор"),
    )
    .await;
    let now = Utc::now().trunc_subsecs(6);
    let mut conn = db.pool.acquire().await.expect("connection");

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");
    assert_eq!(
        completions(&mut conn, &household, now - Duration::days(1))
            .await
            .len(),
        1
    );

    items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        now + Duration::seconds(1),
    )
    .await
    .expect("undo");

    assert!(
        completions(&mut conn, &household, now - Duration::days(1))
            .await
            .is_empty(),
        "an undone completion must disappear"
    );
    assert_eq!(
        completed.completed_at,
        Some(now),
        "completion is recorded at the actual moment"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undoing_a_rename_does_not_add_a_completion() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Вынести мусор"),
    )
    .await;
    let now = Utc::now().trunc_subsecs(6);
    let mut conn = db.pool.acquire().await.expect("connection");

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");
    items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completed.version,
        ItemPatch {
            title: Some("Вынести мусор и картон".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(1),
    )
    .await
    .expect("rename");
    items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        now + Duration::seconds(2),
    )
    .await
    .expect("undo rename");

    let listed = completions(&mut conn, &household, now - Duration::days(1)).await;
    assert_eq!(
        listed.len(),
        1,
        "the compensating event is not a completion"
    );
    assert_eq!(listed[0].completed_at, now);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undoing_a_delete_does_not_add_a_completion() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Вынести мусор"),
    )
    .await;
    let now = Utc::now().trunc_subsecs(6);
    let mut conn = db.pool.acquire().await.expect("connection");

    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");
    items::soft_delete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        now + Duration::seconds(1),
    )
    .await
    .expect("delete");
    items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        now + Duration::seconds(2),
    )
    .await
    .expect("undo delete");

    let listed = completions(&mut conn, &household, now - Duration::days(1)).await;
    assert_eq!(
        listed.len(),
        1,
        "the compensating event is not a completion"
    );
    assert_eq!(listed[0].completed_at, now);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undoing_a_reopen_restores_the_original_completion() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Вынести мусор"),
    )
    .await;
    let now = Utc::now().trunc_subsecs(6);
    let mut conn = db.pool.acquire().await.expect("connection");

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");
    items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(completed.version),
        now + Duration::seconds(1),
    )
    .await
    .expect("reopen");
    items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        now + Duration::seconds(2),
    )
    .await
    .expect("undo reopen");

    let listed = completions(&mut conn, &household, now - Duration::days(1)).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].completed_at, now,
        "the original completion keeps its time"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopen_after_undoing_a_rename_hides_the_old_completion() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Вынести мусор"),
    )
    .await;
    let now = Utc::now().trunc_subsecs(6);
    let mut conn = db.pool.acquire().await.expect("connection");

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");
    items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completed.version,
        ItemPatch {
            title: Some("Вынести мусор и картон".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(1),
    )
    .await
    .expect("rename");
    let restored = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        now + Duration::seconds(2),
    )
    .await
    .expect("undo rename");
    items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(restored.version),
        now + Duration::seconds(3),
    )
    .await
    .expect("reopen");

    assert!(
        completions(&mut conn, &household, now - Duration::days(1))
            .await
            .is_empty(),
        "a compensating completed event must not mask the reopen"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_completion_after_reopen_is_listed() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Вынести мусор"),
    )
    .await;
    let now = Utc::now().trunc_subsecs(6);
    let mut conn = db.pool.acquire().await.expect("connection");

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("first completion");
    let reopened = items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(completed.version),
        now + Duration::seconds(1),
    )
    .await
    .expect("reopen");
    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(reopened.version),
        "Europe/Moscow",
        now + Duration::seconds(2),
    )
    .await
    .expect("second completion");

    let listed = completions(&mut conn, &household, now - Duration::days(1)).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].completed_at, now + Duration::seconds(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_list_id_prefers_the_snapshot_and_falls_back_to_the_item() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Вынести мусор"),
    )
    .await;
    let now = Utc::now().trunc_subsecs(6);
    let mut conn = db.pool.acquire().await.expect("connection");

    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");

    sqlx::query("UPDATE items SET list_id = $2 WHERE id = $1")
        .bind(created.id)
        .bind(household.shopping_list_id)
        .execute(&mut *conn)
        .await
        .expect("move the item");

    let tasks = items::completions::for_list_since(
        &mut conn,
        household.household_id,
        household.tasks_list_id,
        now - Duration::days(1),
    )
    .await
    .expect("tasks completions");
    assert_eq!(
        tasks.len(),
        1,
        "the snapshot list wins over the current item list"
    );
    let shopping = items::completions::for_list_since(
        &mut conn,
        household.household_id,
        household.shopping_list_id,
        now - Duration::days(1),
    )
    .await
    .expect("shopping completions");
    assert!(shopping.is_empty());

    sqlx::query(
        "UPDATE item_events
         SET payload = jsonb_set(payload, '{before,list_id}', '\"not-a-uuid\"'::jsonb)
         WHERE id = $1",
    )
    .bind(tasks[0].event_id)
    .execute(&mut *conn)
    .await
    .expect("break the snapshot list");

    let shopping = items::completions::for_list_since(
        &mut conn,
        household.household_id,
        household.shopping_list_id,
        now - Duration::days(1),
    )
    .await
    .expect("fallback completions");
    assert_eq!(shopping.len(), 1, "a broken snapshot list falls back");

    sqlx::query(
        "UPDATE item_events
         SET payload = jsonb_set(payload, '{before}', (payload->'before') - 'list_id')
         WHERE id = $1",
    )
    .bind(tasks[0].event_id)
    .execute(&mut *conn)
    .await
    .expect("drop the snapshot list");

    let shopping = items::completions::for_list_since(
        &mut conn,
        household.household_id,
        household.shopping_list_id,
        now - Duration::days(1),
    )
    .await
    .expect("fallback completions");
    assert_eq!(shopping.len(), 1, "a missing snapshot list falls back");
    let tasks = items::completions::for_list_since(
        &mut conn,
        household.household_id,
        household.tasks_list_id,
        now - Duration::days(1),
    )
    .await
    .expect("tasks without snapshot list");
    assert!(tasks.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopened_completion_without_undo_link_is_not_listed() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Вынести мусор"),
    )
    .await;
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");
    items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(completed.version),
        now + Duration::seconds(1),
    )
    .await
    .expect("reopen");

    let events = tasklerq::storage::repositories::events::for_item(
        &mut conn,
        household.household_id,
        created.id,
    )
    .await
    .expect("events");
    let reopened = events
        .iter()
        .find(|event| event.event_type == EventType::Reopened)
        .expect("reopened event");
    assert!(
        reopened.undo_of.is_none(),
        "reopen still writes no undo link"
    );

    assert!(
        completions(&mut conn, &household, now - Duration::days(1))
            .await
            .is_empty(),
        "a completion returned to work must disappear"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_keeps_the_title_from_the_moment_of_completion() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Полить цветы"),
    )
    .await;
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");
    items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completed.version,
        ItemPatch {
            title: Some("Полить цветы на балконе".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(1),
    )
    .await
    .expect("rename");

    let listed = completions(&mut conn, &household, now - Duration::days(1)).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, "Полить цветы");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_snapshot_without_title_is_tolerated() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.tasks_list_id, "Вынести мусор");
    input.due_at = Some(Utc::now() + Duration::hours(2));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");

    sqlx::query(
        "UPDATE item_events
         SET payload = jsonb_set(
             payload,
             '{before}',
             ((payload->'before') - 'title') || '{\"due_at\": \"not-a-date\"}'::jsonb
         )
         WHERE item_id = $1 AND event_type = 'completed'",
    )
    .bind(created.id)
    .execute(&mut *conn)
    .await
    .expect("break the snapshot");

    let listed = completions(&mut conn, &household, now - Duration::days(1)).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, items::completions::UNTITLED);
    assert_eq!(listed[0].due_at, None, "a broken due date is tolerated");
    assert_eq!(listed[0].item_id, completed.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_item_completions_are_not_listed() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Вынести мусор"),
    )
    .await;
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");

    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");
    items::soft_delete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        now + Duration::seconds(1),
    )
    .await
    .expect("delete");

    assert!(
        completions(&mut conn, &household, now - Duration::days(1))
            .await
            .is_empty(),
        "deleted items must not contribute completions"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completions_are_filtered_by_list() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");

    let task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Задача"),
    )
    .await;
    let purchase = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &household.owner(),
        support::new_item(household.shopping_list_id, "Молоко"),
    )
    .await;
    let task_id = task.id;
    for item in [task, purchase] {
        items::complete(
            &mut conn,
            household.household_id,
            &household.owner(),
            item.id,
            Some(item.version),
            "Europe/Moscow",
            now,
        )
        .await
        .expect("complete");
    }

    let listed = completions(&mut conn, &household, now - Duration::days(1)).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].item_id, task_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recurring_completions_keep_their_planned_due_dates() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let today = Utc::now().date_naive();
    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_date = Some(today);
    input.recurrence = Some(support::recurrence(
        tasklerq::domain::models::RecurrenceFreq::Daily,
        Vec::new(),
    ));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");

    let first = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("first completion");
    assert_eq!(first.status, ItemStatus::Open);

    // Второе вхождение: следующее вхождение уже наступило. Возвращаем срок и
    // снимаем отметку, чтобы `complete` записал ещё одно выполнение.
    let second_due = today + Duration::days(1);
    sqlx::query("UPDATE items SET completed_at = NULL, due_date = $2 WHERE id = $1")
        .bind(created.id)
        .bind(second_due)
        .execute(&mut *conn)
        .await
        .expect("prepare second occurrence");
    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        None,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("second completion");

    let listed = completions(&mut conn, &household, now - Duration::days(1)).await;
    assert_eq!(listed.len(), 2);
    let mut due_dates: Vec<_> = listed.iter().map(|entry| entry.due_date).collect();
    due_dates.sort();
    assert_eq!(due_dates, vec![Some(today), Some(second_due)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopen_after_the_last_occurrence_keeps_the_earlier_completion() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now().trunc_subsecs(6);
    // `complete` считает «сегодня» в поясе household: при UTC-дате тест
    // ломается после 21:00 UTC, когда в Москве уже следующие сутки.
    let today = now.with_timezone(&chrono_tz::Europe::Moscow).date_naive();
    let tomorrow = today + Duration::days(1);
    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_date = Some(today);
    let mut rule = support::recurrence(tasklerq::domain::models::RecurrenceFreq::Daily, Vec::new());
    rule.until = Some(tomorrow);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");

    // Первое вхождение: серия продолжается, задача остаётся открытой.
    let first = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete the first occurrence");
    assert_eq!(first.status, ItemStatus::Open);

    // Последнее вхождение: следующего нет, задача становится выполненной.
    let second_at = now + Duration::days(1);
    let second = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(first.version),
        "Europe/Moscow",
        second_at,
    )
    .await
    .expect("complete the last occurrence");
    assert_eq!(second.status, ItemStatus::Done);

    items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(second.version),
        second_at + Duration::seconds(1),
    )
    .await
    .expect("reopen the last occurrence");

    let listed = completions(&mut conn, &household, now - Duration::days(1)).await;
    assert_eq!(
        listed.len(),
        1,
        "reopen hides only the last completion, not the earlier one"
    );
    assert_eq!(listed[0].completed_at, now);
}

fn moscow() -> chrono_tz::Tz {
    "Europe/Moscow".parse().expect("timezone")
}

/// Одна страница журнала выполнений household.
async fn journal(
    conn: &mut sqlx::PgConnection,
    household: &support::TestHousehold,
    page: u32,
) -> items::completions::JournalPage {
    items::completions::journal_page(conn, household.household_id, moscow(), page)
        .await
        .expect("journal page")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn journal_keeps_the_title_and_plan_from_the_moment_of_completion() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let due = date(2025, 11, 4);
    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_date = Some(due);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        utc(2025, 11, 6, 10),
    )
    .await
    .expect("complete");
    items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completed.version,
        ItemPatch {
            title: Some("Полить цветы на балконе".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        utc(2025, 11, 6, 11),
    )
    .await
    .expect("rename after completion");

    let page = journal(&mut conn, &household, 0).await;
    assert_eq!(page.entries.len(), 1);
    assert_eq!(
        page.entries[0].completion.title, "Полить цветы",
        "a later rename must not change the recorded completion"
    );
    assert_eq!(page.entries[0].planned_day, Some(due));
    assert_eq!(page.entries[0].completion.due_date, Some(due));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn journal_hides_an_undone_completion() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.tasks_list_id, "Вынести мусор");
    input.due_date = Some(date(2025, 11, 4));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let now = Utc::now().trunc_subsecs(6);
    let mut conn = db.pool.acquire().await.expect("connection");

    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");
    items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        now + Duration::seconds(1),
    )
    .await
    .expect("undo");

    let page = journal(&mut conn, &household, 0).await;
    assert!(
        page.entries.is_empty(),
        "an undone completion must not appear in the journal"
    );
    assert_eq!(page.pages, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn journal_hides_completions_of_a_deleted_task() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.tasks_list_id, "Вынести мусор");
    input.due_date = Some(date(2025, 11, 4));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let now = utc(2025, 11, 6, 10);
    let mut conn = db.pool.acquire().await.expect("connection");

    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");
    items::soft_delete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        now + Duration::seconds(1),
    )
    .await
    .expect("delete");

    let page = journal(&mut conn, &household, 0).await;
    assert!(
        page.entries.is_empty(),
        "a deleted task must not keep its completions in the journal"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn journal_skips_purchases() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.shopping_list_id, "Молоко");
    input.due_date = Some(date(2025, 11, 4));
    let purchase = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");

    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        purchase.id,
        Some(purchase.version),
        "Europe/Moscow",
        utc(2025, 11, 6, 10),
    )
    .await
    .expect("mark the purchase as bought");

    let page = journal(&mut conn, &household, 0).await;
    assert!(
        page.entries.is_empty(),
        "the journal holds task completions only: {page:?}"
    );
    assert_eq!(page.pages, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn journal_lists_every_occurrence_of_a_recurring_task() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let first_due = date(2025, 11, 1);
    let second_due = date(2025, 11, 4);
    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_date = Some(first_due);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Daily, Vec::new()));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let first = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        utc(2025, 11, 1, 9),
    )
    .await
    .expect("complete the first occurrence");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        first.version,
        Due::AllDay(second_due),
        "Europe/Moscow",
        utc(2025, 11, 2, 9),
    )
    .await
    .expect("move to the second occurrence");
    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        utc(2025, 11, 4, 9),
    )
    .await
    .expect("complete the second occurrence");

    let page = journal(&mut conn, &household, 0).await;
    assert_eq!(page.entries.len(), 2, "one record per occurrence");
    let days: Vec<_> = page.entries.iter().map(|entry| entry.planned_day).collect();
    assert_eq!(
        days,
        vec![Some(second_due), Some(first_due)],
        "planned days come from each completion snapshot, latest first"
    );
    let due_dates: Vec<_> = page
        .entries
        .iter()
        .map(|entry| entry.completion.due_date)
        .collect();
    assert_eq!(due_dates, vec![Some(second_due), Some(first_due)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn journal_pages_do_not_overlap_and_put_no_due_last() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    for (index, due) in [Some(date(2025, 11, 5)); 3].into_iter().enumerate() {
        let title = format!("План 5-{}", index + 1);
        let mut input = support::new_item(household.tasks_list_id, &title);
        input.due_date = due;
        let item = support::create_item(
            &db.pool,
            &household,
            household.tasks_list_id,
            &household.owner(),
            input,
        )
        .await;
        items::complete(
            &mut conn,
            household.household_id,
            &household.owner(),
            item.id,
            Some(item.version),
            "Europe/Moscow",
            utc(2025, 11, 6, 8 + index as u32),
        )
        .await
        .expect("complete");
    }
    for (index, due) in [Some(date(2025, 11, 4)); 2].into_iter().enumerate() {
        let title = format!("План 4-{}", index + 1);
        let mut input = support::new_item(household.tasks_list_id, &title);
        input.due_date = due;
        let item = support::create_item(
            &db.pool,
            &household,
            household.tasks_list_id,
            &household.owner(),
            input,
        )
        .await;
        items::complete(
            &mut conn,
            household.household_id,
            &household.owner(),
            item.id,
            Some(item.version),
            "Europe/Moscow",
            utc(2025, 11, 6, 11 + index as u32),
        )
        .await
        .expect("complete");
    }
    let mut input = support::new_item(household.tasks_list_id, "План 3");
    input.due_date = Some(date(2025, 11, 3));
    let item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        Some(item.version),
        "Europe/Moscow",
        utc(2025, 11, 6, 13),
    )
    .await
    .expect("complete");
    for index in 0..5 {
        let title = format!("Без срока {}", index + 1);
        let item = support::create_item(
            &db.pool,
            &household,
            household.tasks_list_id,
            &household.owner(),
            support::new_item(household.tasks_list_id, &title),
        )
        .await;
        items::complete(
            &mut conn,
            household.household_id,
            &household.owner(),
            item.id,
            Some(item.version),
            "Europe/Moscow",
            utc(2025, 11, 6, 14 + index),
        )
        .await
        .expect("complete");
    }

    let first = journal(&mut conn, &household, 0).await;
    assert_eq!(first.page, 0);
    assert_eq!(first.pages, 2);
    assert_eq!(first.entries.len(), 8);
    let titles: Vec<_> = first.entries[..3]
        .iter()
        .map(|entry| entry.completion.title.as_str())
        .collect();
    assert_eq!(
        titles,
        vec!["План 5-3", "План 5-2", "План 5-1"],
        "inside one planned day newer completions come first"
    );
    assert_eq!(first.entries[3].planned_day, Some(date(2025, 11, 4)));
    assert_eq!(first.entries[5].planned_day, Some(date(2025, 11, 3)));
    assert_eq!(first.entries[7].planned_day, None);

    let second = journal(&mut conn, &household, 1).await;
    assert_eq!(second.page, 1);
    assert_eq!(second.pages, 2);
    assert_eq!(second.entries.len(), 3);

    let clamped = journal(&mut conn, &household, 99).await;
    assert_eq!(clamped.page, 1, "a stale page opens the last page");
    assert_eq!(clamped.entries.len(), 3);

    let mut ids: Vec<_> = first
        .entries
        .iter()
        .chain(second.entries.iter())
        .map(|entry| entry.completion.event_id)
        .collect();
    let total = ids.len();
    assert_eq!(total, 11);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), total, "pages must not overlap");

    let days: Vec<_> = first
        .entries
        .iter()
        .chain(second.entries.iter())
        .map(|entry| entry.planned_day)
        .collect();
    let first_no_due = days
        .iter()
        .position(Option::is_none)
        .expect("no-due records are present");
    assert!(
        days[first_no_due..].iter().all(Option::is_none),
        "no-due records come after all planned days"
    );
    assert_eq!(days.iter().filter(|day| day.is_none()).count(), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn journal_planned_day_uses_the_users_timezone_for_a_timed_due() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.tasks_list_id, "Созвон");
    input.due_at = Some(utc(2025, 11, 5, 22));
    let item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");
    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        Some(item.version),
        "Europe/Moscow",
        utc(2025, 11, 6, 10),
    )
    .await
    .expect("complete");

    let moscow = journal(&mut conn, &household, 0).await;
    assert_eq!(
        moscow.entries[0].planned_day,
        Some(date(2025, 11, 6)),
        "22:00 UTC is already 1:00 of the next day in Moscow"
    );

    let new_york: chrono_tz::Tz = "America/New_York".parse().expect("timezone");
    let new_york = items::completions::journal_page(&mut conn, household.household_id, new_york, 0)
        .await
        .expect("journal in another timezone");
    assert_eq!(
        new_york.entries[0].planned_day,
        Some(date(2025, 11, 5)),
        "the same instant is still the previous day in New York"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revert_completion_restores_the_last_occurrence_of_a_recurring_task() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = date(2026, 11, 4);
    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_date = Some(start);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Daily, Vec::new()));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        utc(2026, 11, 4, 12),
    )
    .await
    .expect("complete");
    assert_eq!(completed.status, ItemStatus::Open);
    assert_eq!(completed.due_date, Some(start + Duration::days(1)));
    let completion_id =
        items::completions::latest_for_item(&mut conn, household.household_id, created.id)
            .await
            .expect("latest completion")
            .expect("a completion is recorded")
            .completion
            .event_id;

    let reverted = items::revert_completion(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completion_id,
        utc(2026, 11, 4, 13),
    )
    .await
    .expect("revert the latest completion");
    assert_eq!(reverted.status, ItemStatus::Open);
    assert_eq!(reverted.due_date, Some(start));
    assert_eq!(reverted.version, completed.version + 1);
    assert!(
        items::completions::latest_for_item(&mut conn, household.household_id, created.id)
            .await
            .expect("journal")
            .is_none(),
        "the reverted completion must disappear from the journal"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revert_completion_rejects_an_older_occurrence() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = date(2026, 11, 4);
    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_date = Some(start);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Daily, Vec::new()));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let first = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        utc(2026, 11, 4, 12),
    )
    .await
    .expect("first completion");
    let second = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(first.version),
        "Europe/Moscow",
        utc(2026, 11, 5, 12),
    )
    .await
    .expect("second completion");
    assert_eq!(second.due_date, Some(start + Duration::days(2)));

    let listed =
        items::completions::recent_for_item(&mut conn, household.household_id, created.id, 10)
            .await
            .expect("completions");
    assert_eq!(listed.len(), 2);
    let older = listed[1].event_id;

    let error = items::revert_completion(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        older,
        utc(2026, 11, 5, 13),
    )
    .await
    .expect_err("only the latest completion can be reverted");
    assert!(
        matches!(error, DomainError::Conflict { .. }),
        "expected a conflict, got {error:?}"
    );

    let unchanged = items::get(&mut conn, household.household_id, created.id)
        .await
        .expect("item");
    assert_eq!(unchanged.due_date, second.due_date);
    assert_eq!(unchanged.version, second.version);
    assert_eq!(
        items::completions::recent_for_item(&mut conn, household.household_id, created.id, 10,)
            .await
            .expect("completions")
            .len(),
        2,
        "a rejected revert leaves the journal untouched"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revert_completion_restores_a_moved_occurrence_slot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let slot = date(2026, 11, 10);
    let series_at = Utc
        .with_ymd_and_hms(2026, 11, 10, 6, 0, 0)
        .single()
        .expect("time");
    let moved_to = Utc
        .with_ymd_and_hms(2026, 11, 6, 9, 0, 0)
        .single()
        .expect("time");
    let mut input = support::new_item(household.tasks_list_id, "Встреча");
    input.due_at = Some(series_at);
    let mut rule = support::recurrence(RecurrenceFreq::Weekly, vec![2]);
    rule.until = Some(slot);
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::Timed(moved_to),
        "Europe/Moscow",
        utc(2026, 11, 6, 12),
    )
    .await
    .expect("move the occurrence");
    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(moved.version),
        "Europe/Moscow",
        utc(2026, 11, 6, 12),
    )
    .await
    .expect("complete");
    assert_eq!(completed.status, ItemStatus::Done);
    let completion_id =
        items::completions::latest_for_item(&mut conn, household.household_id, created.id)
            .await
            .expect("latest completion")
            .expect("a completion is recorded")
            .completion
            .event_id;

    let reverted = items::revert_completion(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completion_id,
        utc(2026, 11, 6, 13),
    )
    .await
    .expect("revert");
    assert_eq!(reverted.status, ItemStatus::Open);
    assert_eq!(reverted.due_at, Some(moved_to));
    let rule = reverted.recurrence.as_ref().expect("rule");
    assert_eq!(rule.occurrence_date, Some(slot));
    assert_eq!(
        rule.occurrence_time,
        NaiveTime::from_hms_opt(9, 0, 0),
        "the moved occurrence slot and its series time are restored"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revert_completion_is_unavailable_after_the_task_changed() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = date(2026, 11, 4);
    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_date = Some(start);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Daily, Vec::new()));
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        utc(2026, 11, 4, 12),
    )
    .await
    .expect("complete");
    let completion_id =
        items::completions::latest_for_item(&mut conn, household.household_id, created.id)
            .await
            .expect("latest completion")
            .expect("a completion is recorded")
            .completion
            .event_id;
    let edited = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completed.version,
        ItemPatch {
            title: Some("Полить цветы на балконе".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        utc(2026, 11, 4, 13),
    )
    .await
    .expect("edit after completion");

    let error = items::revert_completion(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completion_id,
        utc(2026, 11, 4, 14),
    )
    .await
    .expect_err("a changed recurring task cannot be reverted");
    assert!(
        matches!(error, DomainError::Conflict { .. }),
        "expected a conflict, got {error:?}"
    );

    let unchanged = items::get(&mut conn, household.household_id, created.id)
        .await
        .expect("item");
    assert_eq!(unchanged.title, "Полить цветы на балконе");
    assert_eq!(unchanged.version, edited.version);
    assert_eq!(unchanged.due_date, edited.due_date);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revert_completion_reopens_a_task_without_recurrence() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let due = date(2026, 11, 4);
    let mut input = support::new_item(household.tasks_list_id, "Оплатить интернет");
    input.due_date = Some(due);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        utc(2026, 11, 4, 12),
    )
    .await
    .expect("complete");
    assert_eq!(completed.status, ItemStatus::Done);
    let completion_id =
        items::completions::latest_for_item(&mut conn, household.household_id, created.id)
            .await
            .expect("latest completion")
            .expect("a completion is recorded")
            .completion
            .event_id;

    let reverted = items::revert_completion(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completion_id,
        utc(2026, 11, 4, 13),
    )
    .await
    .expect("revert");
    assert_eq!(reverted.status, ItemStatus::Open);
    assert_eq!(reverted.due_date, Some(due));
    assert_eq!(reverted.completed_at, None);
    assert!(
        items::completions::latest_for_item(&mut conn, household.household_id, created.id)
            .await
            .expect("journal")
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revert_completion_records_reopened_undo_of() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let due = date(2026, 11, 4);
    let mut input = support::new_item(household.tasks_list_id, "Оплатить интернет");
    input.due_date = Some(due);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");

    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        utc(2026, 11, 4, 12),
    )
    .await
    .expect("complete");
    let completion_id =
        items::completions::latest_for_item(&mut conn, household.household_id, created.id)
            .await
            .expect("latest completion")
            .expect("a completion is recorded")
            .completion
            .event_id;

    items::revert_completion(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completion_id,
        utc(2026, 11, 4, 13),
    )
    .await
    .expect("revert");

    let events = events::for_item(&mut conn, household.household_id, created.id)
        .await
        .expect("events");
    assert!(
        events
            .iter()
            .any(|event| event.event_type == EventType::Reopened
                && event.undo_of == Some(completion_id)),
        "the revert must compensate the completion through undo_of: {events:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_after_reverting_a_completion_does_not_roll_back_an_earlier_action() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let due = date(2026, 11, 4);
    let mut input = support::new_item(household.tasks_list_id, "Оплатить интернет");
    input.due_date = Some(due);
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");
    let now = Utc::now().trunc_subsecs(6);

    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now + Duration::seconds(1),
    )
    .await
    .expect("complete");
    assert_eq!(completed.status, ItemStatus::Done);
    let completion_id =
        items::completions::latest_for_item(&mut conn, household.household_id, created.id)
            .await
            .expect("latest completion")
            .expect("a completion is recorded")
            .completion
            .event_id;

    let reverted = items::revert_completion(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        completion_id,
        now + Duration::seconds(2),
    )
    .await
    .expect("revert the completion");
    assert_eq!(reverted.status, ItemStatus::Open);

    // Возврат выполнения — уже компенсирующее событие (`reopened` с `undo_of`).
    // Повторная отмена не должна спускаться к более раннему действию.
    let error = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        now + Duration::seconds(3),
    )
    .await
    .expect_err("a compensating reopen must not be undone again");
    assert!(
        matches!(&error, DomainError::Conflict { message, .. } if message == "there is no action to undo"),
        "expected the explicit refusal of a repeated undo, got {error:?}"
    );

    let current = items::get(&mut conn, household.household_id, created.id)
        .await
        .expect("item stays");
    assert_eq!(current.status, ItemStatus::Open);
    assert!(current.deleted_at.is_none());
    assert_eq!(current.due_date, Some(due));
    assert_eq!(current.completed_at, None);
    assert_eq!(current.version, reverted.version);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn journal_tolerates_a_broken_due_snapshot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_date = Some(date(2025, 11, 4));
    let item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        input,
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");
    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        Some(item.version),
        "Europe/Moscow",
        utc(2025, 11, 6, 10),
    )
    .await
    .expect("complete");

    let event_id = journal(&mut conn, &household, 0).await.entries[0]
        .completion
        .event_id;
    sqlx::query(
        "UPDATE item_events
         SET payload = jsonb_set(
             jsonb_set(payload, '{before,due_at}', '\"не дата\"'::jsonb),
             '{before,due_date}', '\"infinity\"'::jsonb
         )
         WHERE id = $1",
    )
    .bind(event_id)
    .execute(&mut *conn)
    .await
    .expect("break the due snapshot");

    let page = journal(&mut conn, &household, 0).await;
    assert_eq!(page.entries.len(), 1);
    assert_eq!(
        page.entries[0].planned_day, None,
        "a broken or infinite due goes to the no-due group instead of failing the query"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_an_event_start_keeps_its_timed_duration() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = utc(2026, 11, 10, 14);
    let end = start + Duration::minutes(90);
    let mut input = support::new_item(household.events_list_id, "Маникюр");
    input.due_at = Some(start);
    input.end_at = Some(end);
    let created = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let tomorrow = utc(2026, 11, 11, 16);
    let moved = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        ItemPatch {
            due_at: Field::Value(tomorrow),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("move the event start");

    assert_eq!(moved.due_at, Some(tomorrow));
    assert_eq!(moved.due_date, None);
    assert_eq!(
        moved.end_at,
        Some(tomorrow + Duration::minutes(90)),
        "the end follows the start and keeps the duration"
    );
    assert_eq!(moved.version, created.version + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_an_event_start_with_a_new_end_applies_both() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = utc(2026, 11, 10, 14);
    let mut input = support::new_item(household.events_list_id, "Маникюр");
    input.due_at = Some(start);
    input.end_at = Some(start + Duration::minutes(90));
    let created = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let new_start = utc(2026, 11, 10, 16);
    let new_end = utc(2026, 11, 10, 16) + Duration::minutes(45);
    let moved = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        ItemPatch {
            due_at: Field::Value(new_start),
            end_at: Field::Value(new_end),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("move the event start and end");

    assert_eq!(moved.due_at, Some(new_start));
    assert_eq!(moved.end_at, Some(new_end));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_an_all_day_event_start_keeps_its_duration_in_days() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = date(2027, 3, 5);
    let end = date(2027, 3, 10);
    let mut input = support::new_item(household.events_list_id, "Отпуск");
    input.due_date = Some(start);
    input.end_date = Some(end);
    let created = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        ItemPatch {
            due_date: Field::Value(date(2027, 3, 15)),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("move the all-day event");

    assert_eq!(moved.due_date, Some(date(2027, 3, 15)));
    assert_eq!(moved.due_at, None);
    assert_eq!(
        moved.end_date,
        Some(date(2027, 3, 20)),
        "the inclusive end moves by the same number of days"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_an_all_day_event_start_with_a_new_end_applies_both() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = date(2027, 3, 5);
    let mut input = support::new_item(household.events_list_id, "Отпуск");
    input.due_date = Some(start);
    input.end_date = Some(date(2027, 3, 10));
    let created = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        ItemPatch {
            due_date: Field::Value(date(2027, 3, 25)),
            end_date: Field::Value(date(2027, 3, 27)),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("move the all-day event with a new end");

    assert_eq!(moved.due_date, Some(date(2027, 3, 25)));
    assert_eq!(moved.end_date, Some(date(2027, 3, 27)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_an_event_to_another_events_list_keeps_start_and_end() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = utc(2026, 11, 10, 14);
    let end = start + Duration::minutes(90);
    let mut input = support::new_item(household.events_list_id, "Маникюр");
    input.due_at = Some(start);
    input.end_at = Some(end);
    let created = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let school = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Events,
        "Школа",
        Utc::now(),
    )
    .await
    .expect("second events list");
    let moved = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        ItemPatch {
            list_id: Some(school.id),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("move the event to another calendar");

    assert_eq!(moved.list_id, school.id);
    assert_eq!(moved.due_at, Some(start));
    assert_eq!(moved.end_at, Some(end));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_a_task_into_an_events_list_is_rejected() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Купить хлеб"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let error = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        task.id,
        task.version,
        ItemPatch {
            list_id: Some(household.events_list_id),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect_err("a task must not move into an events list");
    assert!(matches!(error, DomainError::Validation(_)), "{error:?}");

    let current = items::get(&mut conn, household.household_id, task.id)
        .await
        .expect("task stays");
    assert_eq!(current.list_id, household.tasks_list_id);
    assert_eq!(current.version, task.version);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_an_event_into_a_task_list_is_rejected() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = utc(2026, 11, 10, 14);
    let mut input = support::new_item(household.events_list_id, "Маникюр");
    input.due_at = Some(start);
    input.end_at = Some(start + Duration::minutes(90));
    let event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let error = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        event.id,
        event.version,
        ItemPatch {
            list_id: Some(household.tasks_list_id),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect_err("an event must not move into a task list");
    assert!(matches!(error, DomainError::Validation(_)), "{error:?}");

    let current = items::get(&mut conn, household.household_id, event.id)
        .await
        .expect("event stays");
    assert_eq!(current.list_id, household.events_list_id);
    assert_eq!(current.version, event.version);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completing_or_reopening_an_event_is_rejected() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = utc(2026, 11, 10, 14);
    let mut input = support::new_item(household.events_list_id, "Маникюр");
    input.due_at = Some(start);
    input.end_at = Some(start + Duration::minutes(90));
    let event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let error = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        event.id,
        Some(event.version),
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect_err("an event cannot be completed");
    assert!(matches!(error, DomainError::Validation(_)), "{error:?}");

    let error = items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        event.id,
        Some(event.version),
        Utc::now(),
    )
    .await
    .expect_err("an event cannot be reopened");
    assert!(matches!(error, DomainError::Validation(_)), "{error:?}");

    let current = items::get(&mut conn, household.household_id, event.id)
        .await
        .expect("event stays");
    assert_eq!(current.status, ItemStatus::Open);
    assert_eq!(current.version, event.version);
    assert!(current.completed_at.is_none());
    assert_eq!(current.due_at, Some(start));
    assert_eq!(current.end_at, Some(start + Duration::minutes(90)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_past_event_is_not_counted_as_overdue() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = utc(2026, 11, 10, 12);
    let mut task = support::new_item(household.tasks_list_id, "Просроченная задача");
    task.due_date = Some(date(2026, 11, 9));
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        task,
    )
    .await;

    let mut event = support::new_item(household.events_list_id, "Прошедшее событие");
    event.due_at = Some(utc(2026, 11, 9, 10));
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        event,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let counts = items::menu_counts(&mut conn, household.household_id, "Europe/Moscow", now)
        .await
        .expect("menu counts");

    assert_eq!(counts.overdue_tasks, 1, "only the task is overdue");
    assert_eq!(counts.open_tasks, 1, "the event is not an open task");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completions_never_include_events() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = utc(2026, 11, 10, 14);
    let mut input = support::new_item(household.events_list_id, "Маникюр");
    input.due_at = Some(start);
    input.end_at = Some(start + Duration::minutes(90));
    let event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    // Даже устаревшая или битая запись журнала не делает событие выполненным.
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");
    sqlx::query(
        "INSERT INTO item_events (
             id, household_id, item_id, actor_user_id, actor_type, event_type,
             payload, created_at
         )
         VALUES ($1, $2, $3, $4, 'user', 'completed', '{}'::jsonb, $5)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(household.household_id)
    .bind(event.id)
    .bind(household.owner_id)
    .bind(now)
    .execute(&mut *conn)
    .await
    .expect("a stale completion record");

    let household_completions = items::completions::for_household_since(
        &mut conn,
        household.household_id,
        now - Duration::days(1),
    )
    .await
    .expect("household completions");
    assert!(household_completions.is_empty());

    let item_completions =
        items::completions::recent_for_item(&mut conn, household.household_id, event.id, 10)
            .await
            .expect("item completions");
    assert!(item_completions.is_empty());

    let page = journal(&mut conn, &household, 0).await;
    assert!(page.entries.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reverting_a_completion_of_an_event_is_rejected() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = utc(2026, 11, 10, 14);
    let mut input = support::new_item(household.events_list_id, "Маникюр");
    input.due_at = Some(start);
    input.end_at = Some(start + Duration::minutes(90));
    let event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    // Выполнения у события быть не может, поэтому отказ обязан идти от типа
    // элемента, а не от отсутствия записи выполнения.
    let error = items::revert_completion(
        &mut conn,
        household.household_id,
        &household.owner(),
        event.id,
        uuid::Uuid::now_v7(),
        Utc::now(),
    )
    .await
    .expect_err("a completion of an event cannot be reverted");
    assert!(matches!(error, DomainError::Validation(_)), "{error:?}");

    let current = items::get(&mut conn, household.household_id, event.id)
        .await
        .expect("event stays");
    assert_eq!(current.status, ItemStatus::Open);
    assert_eq!(current.version, event.version);
    assert_eq!(current.due_at, Some(start));
    assert_eq!(current.end_at, Some(start + Duration::minutes(90)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shifting_an_event_start_past_the_datetime_limit_is_rejected() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let end = DateTime::<Utc>::MAX_UTC - Duration::hours(1);
    let start = end - Duration::days(1);
    let mut input = support::new_item(household.events_list_id, "Край времени");
    input.due_at = Some(start);
    input.end_at = Some(end);
    let event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let error = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        event.id,
        event.version,
        ItemPatch {
            due_at: Field::Value(end),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect_err("an end beyond the representable range must be rejected");
    assert!(matches!(error, DomainError::Validation(_)), "{error:?}");

    let current = items::get(&mut conn, household.household_id, event.id)
        .await
        .expect("event stays");
    assert_eq!(current.version, event.version);
    assert_eq!(current.due_at, event.due_at);
    assert_eq!(current.end_at, event.end_at);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shifting_an_all_day_event_start_past_the_date_limit_is_rejected() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let end = NaiveDate::MAX;
    let start = end - Duration::days(1);
    let mut input = support::new_item(household.events_list_id, "Крайний день");
    input.due_date = Some(start);
    input.end_date = Some(end);
    let event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let error = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        event.id,
        event.version,
        ItemPatch {
            due_date: Field::Value(end),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect_err("an end beyond the representable range must be rejected");
    assert!(matches!(error, DomainError::Validation(_)), "{error:?}");

    let current = items::get(&mut conn, household.household_id, event.id)
        .await
        .expect("event stays");
    assert_eq!(current.version, event.version);
    assert_eq!(current.due_date, Some(start));
    assert_eq!(current.end_date, Some(end));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_explicit_null_end_clears_it_when_the_start_moves() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = utc(2026, 11, 10, 14);
    let mut input = support::new_item(household.events_list_id, "Маникюр");
    input.due_at = Some(start);
    input.end_at = Some(start + Duration::minutes(90));
    let event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let moved_start = utc(2026, 11, 11, 16);
    let moved = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        event.id,
        event.version,
        ItemPatch {
            due_at: Field::Value(moved_start),
            end_at: Field::Null,
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("move the start and clear the end");

    assert_eq!(moved.due_at, Some(moved_start));
    assert_eq!(
        moved.end_at, None,
        "an explicit null end must be cleared, not shifted"
    );
    assert_eq!(moved.end_date, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changing_the_start_kind_of_an_event_with_an_end_is_rejected() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = utc(2026, 11, 10, 14);
    let end = start + Duration::minutes(90);
    let mut input = support::new_item(household.events_list_id, "Маникюр");
    input.due_at = Some(start);
    input.end_at = Some(end);
    let event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let error = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        event.id,
        event.version,
        ItemPatch {
            due_date: Field::Value(date(2026, 11, 10)),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect_err("a timed end does not fit an all-day start");
    assert!(matches!(error, DomainError::Validation(_)), "{error:?}");

    let current = items::get(&mut conn, household.household_id, event.id)
        .await
        .expect("event stays");
    assert_eq!(current.version, event.version);
    assert_eq!(current.due_at, Some(start));
    assert_eq!(current.due_date, None);
    assert_eq!(current.end_at, Some(end));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_weekly_event_keeps_its_duration_and_local_start_in_the_series() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    // Вторник 10 ноября 2026, 18:00–19:00 по Москве.
    let start = utc(2026, 11, 10, 15);
    let end = utc(2026, 11, 10, 16);
    let mut input = support::new_item(household.events_list_id, "Тренировка");
    input.due_at = Some(start);
    input.end_at = Some(end);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));

    let created = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    assert_eq!(created.due_at, Some(start));
    assert_eq!(created.end_at, Some(end));
    let rule = created.recurrence.as_ref().expect("weekly recurrence");
    let next = rule
        .next_after(Due::Timed(start), end)
        .expect("next occurrence")
        .expect("the series continues");
    let Due::Timed(next_start) = next else {
        panic!("a timed series must produce a timed occurrence");
    };
    assert_eq!(
        next_start,
        start + Duration::days(7),
        "the next occurrence is the following Tuesday at the same time"
    );
    assert_eq!(
        next_start + (end - start),
        utc(2026, 11, 17, 16),
        "each occurrence keeps the 18:00–19:00 duration"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_monthly_multi_day_event_keeps_its_inclusive_length() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = date(2027, 3, 1);
    let end = date(2027, 3, 3);
    let mut input = support::new_item(household.events_list_id, "Отчётный период");
    input.due_date = Some(start);
    input.end_date = Some(end);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Monthly, Vec::new()));

    let created = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    assert_eq!(created.due_date, Some(start));
    assert_eq!(created.end_date, Some(end));
    let rule = created.recurrence.as_ref().expect("monthly recurrence");
    let next = rule
        .next_after(Due::AllDay(start), utc(2027, 3, 4, 0))
        .expect("next occurrence")
        .expect("the series continues");
    let Due::AllDay(next_start) = next else {
        panic!("an all-day series must produce an all-day occurrence");
    };
    assert_eq!(next_start, date(2027, 4, 1));
    assert_eq!(
        next_start + (end - start),
        date(2027, 4, 3),
        "the next occurrence also occupies three days"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescheduling_an_event_occurrence_keeps_its_local_time_after_the_offset_changes() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    sqlx::query("UPDATE households SET timezone = 'America/New_York' WHERE id = $1")
        .bind(household.household_id)
        .execute(&db.pool)
        .await
        .expect("household timezone");
    let new_york: chrono_tz::Tz = "America/New_York".parse().expect("timezone");
    // Вторник 27 октября 2026, 18:00–19:00 по Нью-Йорку, ещё летнее время
    // (UTC−4). Следующее вхождение переносится на среду 4 ноября, уже зимнее
    // время (UTC−5).
    let start = utc(2026, 10, 27, 22);
    let end = utc(2026, 10, 27, 23);
    let mut input = support::new_item(household.events_list_id, "Тренировка");
    input.due_at = Some(start);
    input.end_at = Some(end);
    let mut rule = support::recurrence(RecurrenceFreq::Weekly, vec![2]);
    rule.timezone = Some("America/New_York".into());
    input.recurrence = Some(rule);
    let created = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let moved_start = utc(2026, 11, 5, 0); // 4 ноября, 19:00 EST
    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::Timed(moved_start),
        "America/New_York",
        utc(2026, 11, 4, 20),
    )
    .await
    .expect("move the nearest occurrence");

    let moved_end = moved.end_at.expect("the end follows the start");
    let local_start = moved_start.with_timezone(&new_york);
    let local_end = moved_end.with_timezone(&new_york);
    assert_eq!(local_start.date_naive(), date(2026, 11, 4));
    assert_eq!(
        local_start.time(),
        NaiveTime::from_hms_opt(19, 0, 0).unwrap()
    );
    assert_eq!(local_end.date_naive(), date(2026, 11, 4));
    assert_eq!(local_end.time(), NaiveTime::from_hms_opt(20, 0, 0).unwrap());
    assert_eq!(
        moved_end - moved_start,
        end - start,
        "the absolute duration is preserved"
    );

    let rule = moved.recurrence.as_ref().expect("the series is kept");
    assert_eq!(rule.occurrence_date, Some(date(2026, 10, 27)));
    let next = rule
        .next_after(Due::Timed(moved_start), moved_end)
        .expect("next occurrence")
        .expect("the series continues");
    let Due::Timed(next_start) = next else {
        panic!("a timed series must produce a timed occurrence");
    };
    let local_next = next_start.with_timezone(&new_york);
    assert_eq!(
        local_next.date_naive(),
        date(2026, 11, 10),
        "after the moved Wednesday the series returns to Tuesday"
    );
    assert_eq!(
        local_next.time(),
        NaiveTime::from_hms_opt(18, 0, 0).unwrap(),
        "the next occurrence uses the series time, not the moved one"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rescheduling_a_multi_day_event_occurrence_keeps_its_length() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let start = date(2027, 3, 1);
    let end = date(2027, 3, 3);
    let mut input = support::new_item(household.events_list_id, "Отчётный период");
    input.due_date = Some(start);
    input.end_date = Some(end);
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Monthly, Vec::new()));
    let created = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        created.version,
        Due::AllDay(date(2027, 3, 10)),
        "Europe/Moscow",
        utc(2027, 3, 10, 8),
    )
    .await
    .expect("move the multi-day occurrence");

    assert_eq!(moved.due_date, Some(date(2027, 3, 10)));
    assert_eq!(moved.end_date, Some(date(2027, 3, 12)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn member_cannot_delete_or_undo_another_members_voice_attributed_action() {
    use tasklerq::domain::models::{Actor, ActorType, ItemSource, UserRole};
    use tasklerq::http::api::integration_actor_for;
    use uuid::Uuid;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    // Второй участник с ролью member (A), помимо household.member (B) и owner.
    let member_a_id = Uuid::now_v7();
    let tg_id = support::next_telegram_id();
    sqlx::query(
        "INSERT INTO users (
             id, household_id, telegram_user_id, telegram_chat_id, display_name,
             role, settings, created_at, updated_at
         )
         VALUES ($1, $2, $3, $3, 'Member A', 'member', '{}'::jsonb, $4, $4)",
    )
    .bind(member_a_id)
    .bind(household.household_id)
    .bind(tg_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .expect("insert member A");

    let member_a = Actor::user(member_a_id, UserRole::Member);
    let member_b = household.member();
    let voice_a = integration_actor_for(ItemSource::HaVoice, Some(member_a_id));
    let voice_integration = integration_actor_for(ItemSource::HaVoice, None);

    let mut input = support::new_item(household.tasks_list_id, "Голосовая задача A");
    input.source = ItemSource::HaVoice;
    let created = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &voice_a,
        input,
    )
    .await;
    assert_eq!(created.created_by_user_id, Some(member_a_id));

    let mut conn = db.pool.acquire().await.expect("connection");

    // 1. Участник B (member) не может удалить голосовую задачу, созданную с created_by_user_id = A.
    let delete_err = items::soft_delete(
        &mut conn,
        household.household_id,
        &member_b,
        created.id,
        now,
    )
    .await
    .expect_err("member B must not delete A's voice task");
    assert!(
        matches!(delete_err, DomainError::Forbidden(_)),
        "expected Forbidden, got {delete_err:?}"
    );
    let still_open = items::get(&mut conn, household.household_id, created.id)
        .await
        .expect("task stays accessible");
    assert!(still_open.deleted_at.is_none());

    // 2. Голосовое завершение от имени A: member B получает can_undo = false и 403.
    let action_at = Utc::now() + Duration::seconds(1);
    let completed = items::complete(
        &mut conn,
        household.household_id,
        &voice_a,
        created.id,
        None,
        "Europe/Moscow",
        action_at,
    )
    .await
    .expect("voice complete");
    assert_eq!(completed.completed_by_user_id, Some(member_a_id));

    let latest = events::latest(&mut conn, household.household_id, created.id)
        .await
        .expect("latest event")
        .expect("event exists");
    assert_eq!(latest.event_type, EventType::Completed);
    assert_eq!(latest.actor_user_id, Some(member_a_id));
    assert_eq!(latest.actor_type, ActorType::Voice);

    assert!(!items::can_undo(
        latest.actor_user_id,
        household.member_id,
        UserRole::Member
    ));
    assert!(items::can_undo(
        latest.actor_user_id,
        member_a_id,
        UserRole::Member
    ));
    assert!(items::can_undo(
        latest.actor_user_id,
        household.owner_id,
        UserRole::Owner
    ));

    let undo_err = items::undo_last(
        &mut conn,
        household.household_id,
        &member_b,
        created.id,
        action_at + Duration::seconds(1),
    )
    .await
    .expect_err("member B must not undo A's voice completion");
    assert!(
        matches!(undo_err, DomainError::Forbidden(_)),
        "expected Forbidden, got {undo_err:?}"
    );

    // Сам A может отменить своё голосовое действие.
    let undone_by_a = items::undo_last(
        &mut conn,
        household.household_id,
        &member_a,
        created.id,
        action_at + Duration::seconds(2),
    )
    .await
    .expect("member A can undo their own voice completion");
    assert_eq!(undone_by_a.status, ItemStatus::Open);

    // Owner может отменить голосовое действие A.
    let _ = items::complete(
        &mut conn,
        household.household_id,
        &voice_a,
        created.id,
        None,
        "Europe/Moscow",
        action_at + Duration::seconds(3),
    )
    .await
    .expect("second voice complete");
    let undone_by_owner = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        created.id,
        action_at + Duration::seconds(4),
    )
    .await
    .expect("owner can undo A's voice completion");
    assert_eq!(undone_by_owner.status, ItemStatus::Open);

    // Интеграционный актор может отменить голосовое действие A.
    let _ = items::complete(
        &mut conn,
        household.household_id,
        &voice_a,
        created.id,
        None,
        "Europe/Moscow",
        action_at + Duration::seconds(5),
    )
    .await
    .expect("third voice complete");
    let undone_by_integration = items::undo_last(
        &mut conn,
        household.household_id,
        &voice_integration,
        created.id,
        action_at + Duration::seconds(6),
    )
    .await
    .expect("integration actor can undo A's voice completion");
    assert_eq!(undone_by_integration.status, ItemStatus::Open);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_category_is_preserved_on_reopen_and_restored_or_degraded_on_undo() {
    use tasklerq::storage::repositories::shopping;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");

    let cat_keep = shopping::create_category(&mut conn, household.household_id, "Отдел A", now)
        .await
        .expect("cat A");
    let cat_delete = shopping::create_category(&mut conn, household.household_id, "Отдел B", now)
        .await
        .expect("cat B");

    // 1. Reopen сохраняет category_id.
    let mut item_a = support::new_item(household.shopping_list_id, "Йогурт");
    item_a.category_id = Field::Value(cat_keep.id);
    let item_a = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        item_a,
    )
    .await;
    let completed = items::complete(
        &mut conn,
        household.household_id,
        &actor,
        item_a.id,
        Some(item_a.version),
        "Europe/Moscow",
        now + Duration::seconds(1),
    )
    .await
    .expect("complete");
    assert_eq!(completed.category_id, Some(cat_keep.id));

    let reopened = items::reopen(
        &mut conn,
        household.household_id,
        &actor,
        item_a.id,
        Some(completed.version),
        now + Duration::seconds(2),
    )
    .await
    .expect("reopen");
    assert_eq!(reopened.status, ItemStatus::Open);
    assert_eq!(reopened.category_id, Some(cat_keep.id));

    // 2. Undo восстанавливает существующую категорию и НЕ откатывает память household.
    let updated_a = items::update(
        &mut conn,
        household.household_id,
        &actor,
        reopened.id,
        reopened.version,
        ItemPatch {
            category_id: Field::Value(cat_delete.id),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(3),
    )
    .await
    .expect("switch category to B");
    assert_eq!(updated_a.category_id, Some(cat_delete.id));
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "йогурт")
            .await
            .expect("memory updated to B"),
        Some(cat_delete.id)
    );

    let undone_a = items::undo_last(
        &mut conn,
        household.household_id,
        &actor,
        updated_a.id,
        now + Duration::seconds(4),
    )
    .await
    .expect("undo category change");
    assert_eq!(undone_a.category_id, Some(cat_keep.id));
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "йогурт")
            .await
            .expect("undo must not roll back memory"),
        Some(cat_delete.id)
    );

    // 3. Undo после удаления прежней категории мягко деградирует category_id в None без ошибки FK.
    let mut item_b = support::new_item(household.shopping_list_id, "Кефир");
    item_b.category_id = Field::Value(cat_delete.id);
    let item_b = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        item_b,
    )
    .await;
    let deleted_b = items::soft_delete(
        &mut conn,
        household.household_id,
        &actor,
        item_b.id,
        now + Duration::seconds(5),
    )
    .await
    .expect("soft delete item_b");
    assert!(deleted_b.deleted_at.is_some());

    // Удаляем категорию B; мягко удалённый item_b не меняет version, так что undo доступен.
    shopping::delete_category(
        &mut conn,
        household.household_id,
        cat_delete.id,
        now + Duration::seconds(6),
    )
    .await
    .expect("delete cat B");

    let restored_b = items::undo_last(
        &mut conn,
        household.household_id,
        &actor,
        item_b.id,
        now + Duration::seconds(7),
    )
    .await
    .expect("undo must degrade deleted category to None");
    assert!(restored_b.deleted_at.is_none());
    assert_eq!(restored_b.category_id, None);
}

async fn wait_for_backend_lock(pool: &sqlx::PgPool, pid: i32) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let wait_event_type: Option<String> =
            sqlx::query_scalar("SELECT wait_event_type FROM pg_stat_activity WHERE pid = $1")
                .bind(pid)
                .fetch_optional(pool)
                .await
                .expect("pg_stat_activity query")
                .flatten();
        if wait_event_type.as_deref() == Some("Lock") {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for backend pid {pid} to block on a lock (last wait_event_type={wait_event_type:?})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_category_and_item_update_do_not_deadlock() {
    use tasklerq::storage::repositories::shopping;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let now = Utc::now().trunc_subsecs(0);

    let mut setup_conn = db.pool.acquire().await.expect("setup connection");
    let cat = shopping::create_category(
        &mut setup_conn,
        household.household_id,
        "Отдел deadlock update",
        now,
    )
    .await
    .expect("create category");
    drop(setup_conn);

    let mut new_item = support::new_item(household.shopping_list_id, "Молоко");
    new_item.category_id = Field::Value(cat.id);
    let item = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        new_item,
    )
    .await;
    let now = item.created_at;

    // T1 удерживает FOR UPDATE на shopping_categories(C), как первый шаг delete_category.
    let mut tx1 = db.pool.begin().await.expect("tx1");
    let locked: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM shopping_categories
         WHERE id = $1 AND household_id = $2
         FOR UPDATE",
    )
    .bind(cat.id)
    .bind(household.household_id)
    .fetch_optional(&mut *tx1)
    .await
    .expect("lock category in tx1");
    assert_eq!(locked, Some(cat.id));

    let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
    let pool2 = db.pool.clone();
    let household_id = household.household_id;
    let actor2 = actor.clone();
    let item_id = item.id;
    let item_version = item.version;
    let cat_id = cat.id;

    let t2 = tokio::spawn(async move {
        let mut tx2 = pool2.begin().await.expect("tx2");
        let pid2: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *tx2)
            .await
            .expect("pid2");
        let _ = pid_tx.send(pid2);

        let res = items::update(
            &mut tx2,
            household_id,
            &actor2,
            item_id,
            item_version,
            ItemPatch {
                title: Some("Молоко свежее".into()),
                category_id: Field::Value(cat_id),
                ..ItemPatch::default()
            },
            "Europe/Moscow",
            now + Duration::seconds(1),
        )
        .await;
        if res.is_ok() {
            tx2.commit().await.expect("tx2 commit");
        } else {
            let _ = tx2.rollback().await;
        }
        res
    });

    let pid2 = pid_rx.await.expect("receive pid2");
    wait_for_backend_lock(&db.pool, pid2).await;

    shopping::delete_category(
        &mut tx1,
        household.household_id,
        cat.id,
        now + Duration::seconds(2),
    )
    .await
    .expect("delete_category in T1 must complete without 40P01 deadlock");
    tx1.commit().await.expect("tx1 commit");

    let t2_res = t2.await.expect("t2 join");
    assert!(
        matches!(t2_res, Err(DomainError::Validation(_))),
        "expected DomainError::Validation after concurrent delete_category, got {t2_res:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_category_and_undo_last_do_not_deadlock() {
    use tasklerq::storage::repositories::shopping;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let now = Utc::now().trunc_subsecs(0);

    let mut setup_conn = db.pool.acquire().await.expect("setup connection");
    let cat = shopping::create_category(
        &mut setup_conn,
        household.household_id,
        "Отдел deadlock undo",
        now,
    )
    .await
    .expect("create category");

    let mut new_item = support::new_item(household.shopping_list_id, "Кефир");
    new_item.category_id = Field::Value(cat.id);
    let item = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        new_item,
    )
    .await;
    let now = item.created_at;

    // Обновляем название, сохраняя category_id = Some(cat.id):
    // в items лежит cat.id, и в latest undoable event before.category_id == Some(cat.id).
    let updated = items::update(
        &mut setup_conn,
        household.household_id,
        &actor,
        item.id,
        item.version,
        ItemPatch {
            title: Some("Кефир 2.5%".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(1),
    )
    .await
    .expect("update item title");
    assert_eq!(updated.category_id, Some(cat.id));
    drop(setup_conn);

    let mut tx1 = db.pool.begin().await.expect("tx1");
    let locked: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM shopping_categories
         WHERE id = $1 AND household_id = $2
         FOR UPDATE",
    )
    .bind(cat.id)
    .bind(household.household_id)
    .fetch_optional(&mut *tx1)
    .await
    .expect("lock category in tx1");
    assert_eq!(locked, Some(cat.id));

    let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
    let pool2 = db.pool.clone();
    let household_id = household.household_id;
    let actor2 = actor.clone();
    let item_id = item.id;

    let t2 = tokio::spawn(async move {
        let mut tx2 = pool2.begin().await.expect("tx2");
        let pid2: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *tx2)
            .await
            .expect("pid2");
        let _ = pid_tx.send(pid2);

        let res = items::undo_last(
            &mut tx2,
            household_id,
            &actor2,
            item_id,
            now + Duration::seconds(2),
        )
        .await;
        if res.is_ok() {
            tx2.commit().await.expect("tx2 commit");
        } else {
            let _ = tx2.rollback().await;
        }
        res
    });

    let pid2 = pid_rx.await.expect("receive pid2");
    wait_for_backend_lock(&db.pool, pid2).await;

    shopping::delete_category(
        &mut tx1,
        household.household_id,
        cat.id,
        now + Duration::seconds(3),
    )
    .await
    .expect("delete_category in T1 must complete without 40P01 deadlock");
    tx1.commit().await.expect("tx1 commit");

    let restored = t2
        .await
        .expect("t2 join")
        .expect("undo_last must complete without 40P01 deadlock");
    assert_eq!(restored.title, "Кефир");
    assert_eq!(restored.category_id, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_category_and_bulk_undo_do_not_deadlock() {
    use tasklerq::domain::bulk::{BulkOperation, BulkTarget};
    use tasklerq::storage::repositories::{bulk, shopping};

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let now = Utc::now().trunc_subsecs(0);

    let mut setup_conn = db.pool.acquire().await.expect("setup connection");
    let cat = shopping::create_category(
        &mut setup_conn,
        household.household_id,
        "Отдел deadlock bulk undo",
        now,
    )
    .await
    .expect("create category");

    let mut new_item = support::new_item(household.shopping_list_id, "Сыр");
    new_item.category_id = Field::Value(cat.id);
    let item = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        new_item,
    )
    .await;
    let now = item.created_at;

    let applied = bulk::apply(
        &mut setup_conn,
        household.household_id,
        &actor,
        &BulkTarget::ItemIds(vec![item.id]),
        None,
        &BulkOperation::Complete,
        false,
        "Europe/Moscow",
        now + Duration::seconds(1),
    )
    .await
    .expect("bulk complete");
    let bulk_id = applied.bulk_operation_id.expect("bulk_operation_id");
    drop(setup_conn);

    let mut tx1 = db.pool.begin().await.expect("tx1");
    let locked: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM shopping_categories
         WHERE id = $1 AND household_id = $2
         FOR UPDATE",
    )
    .bind(cat.id)
    .bind(household.household_id)
    .fetch_optional(&mut *tx1)
    .await
    .expect("lock category in tx1");
    assert_eq!(locked, Some(cat.id));

    let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
    let pool2 = db.pool.clone();
    let household_id = household.household_id;
    let actor2 = actor.clone();

    let t2 = tokio::spawn(async move {
        let mut tx2 = pool2.begin().await.expect("tx2");
        let pid2: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *tx2)
            .await
            .expect("pid2");
        let _ = pid_tx.send(pid2);

        let res = bulk::undo(
            &mut tx2,
            household_id,
            &actor2,
            bulk_id,
            now + Duration::seconds(2),
        )
        .await;
        if res.is_ok() {
            tx2.commit().await.expect("tx2 commit");
        } else {
            let _ = tx2.rollback().await;
        }
        res
    });

    let pid2 = pid_rx.await.expect("receive pid2");
    wait_for_backend_lock(&db.pool, pid2).await;

    shopping::delete_category(
        &mut tx1,
        household.household_id,
        cat.id,
        now + Duration::seconds(3),
    )
    .await
    .expect("delete_category in T1 must complete without 40P01 deadlock");
    tx1.commit().await.expect("tx1 commit");

    let undo_res = t2
        .await
        .expect("t2 join")
        .expect("bulk::undo must complete without 40P01 deadlock");
    assert_eq!(
        undo_res.undone_count, 1,
        "expected 1 undone item, skipped={:?}",
        undo_res.skipped
    );
    assert_eq!(undo_res.undone_ids, vec![item.id]);

    let mut check_conn = db.pool.acquire().await.expect("check connection");
    let reloaded = items::get(&mut check_conn, household.household_id, item.id)
        .await
        .expect("reload item");
    assert_eq!(reloaded.status, ItemStatus::Open);
    assert_eq!(reloaded.category_id, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undo_last_rejects_concurrent_category_change_without_deadlock() {
    use tasklerq::storage::repositories::shopping;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let base_now = Utc::now().trunc_subsecs(0);

    let mut setup_conn = db.pool.acquire().await.expect("setup connection");
    let cat1 = shopping::create_category(
        &mut setup_conn,
        household.household_id,
        "Отдел TOCTOU 1",
        base_now,
    )
    .await
    .expect("create cat1");
    let cat2 = shopping::create_category(
        &mut setup_conn,
        household.household_id,
        "Отдел TOCTOU 2",
        base_now,
    )
    .await
    .expect("create cat2");

    let mut new_item = support::new_item(household.shopping_list_id, "Творог");
    new_item.category_id = Field::Value(cat1.id);
    let item = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        new_item,
    )
    .await;
    let now = item.created_at;

    // E1: смена категории cat1 -> cat2 (before.category_id = Some(cat1)).
    let moved = items::update(
        &mut setup_conn,
        household.household_id,
        &actor,
        item.id,
        item.version,
        ItemPatch {
            category_id: Field::Value(cat2.id),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(1),
    )
    .await
    .expect("move item to cat2");
    drop(setup_conn);

    // T_hold удерживает FOR UPDATE на cat1, чтобы остановить T2 точно между
    // первым latest_undoable (предзахват cat1) и row_by_id(item).
    let mut tx_hold = db.pool.begin().await.expect("tx_hold");
    let locked1: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM shopping_categories
         WHERE id = $1 AND household_id = $2
         FOR UPDATE",
    )
    .bind(cat1.id)
    .bind(household.household_id)
    .fetch_optional(&mut *tx_hold)
    .await
    .expect("lock cat1 in tx_hold");
    assert_eq!(locked1, Some(cat1.id));

    let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
    let pool2 = db.pool.clone();
    let household_id = household.household_id;
    let actor2 = actor.clone();
    let item_id = item.id;

    let t2 = tokio::spawn(async move {
        let mut tx2 = pool2.begin().await.expect("tx2");
        let pid2: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *tx2)
            .await
            .expect("pid2");
        let _ = pid_tx.send(pid2);

        let res = items::undo_last(
            &mut tx2,
            household_id,
            &actor2,
            item_id,
            now + Duration::seconds(3),
        )
        .await;
        if res.is_ok() {
            tx2.commit().await.expect("tx2 commit");
        } else {
            let _ = tx2.rollback().await;
        }
        res
    });

    let pid2 = pid_rx.await.expect("receive pid2");
    wait_for_backend_lock(&db.pool, pid2).await;

    // Пока T2 ждёт cat1, T3 коммитит E2 (before.category_id = Some(cat2)).
    let mut t3_conn = db.pool.acquire().await.expect("t3 connection");
    items::update(
        &mut t3_conn,
        household.household_id,
        &actor,
        item.id,
        moved.version,
        ItemPatch {
            title: Some("Творог 5%".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(2),
    )
    .await
    .expect("t3 update item");
    drop(t3_conn);

    // T1 удерживает FOR UPDATE на cat2 (имитация конкурентного delete_category(cat2)).
    let mut tx1 = db.pool.begin().await.expect("tx1");
    let locked2: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM shopping_categories
         WHERE id = $1 AND household_id = $2
         FOR UPDATE",
    )
    .bind(cat2.id)
    .bind(household.household_id)
    .fetch_optional(&mut *tx1)
    .await
    .expect("lock cat2 in tx1");
    assert_eq!(locked2, Some(cat2.id));

    // Отпускаем cat1: T2 проходит к row_by_id(item), видит E2 с непредзахваченной cat2
    // и должна вернуть Conflict без обращения к shopping_categories(cat2).
    tx_hold.rollback().await.expect("rollback tx_hold");

    let t2_res = tokio::time::timeout(std::time::Duration::from_secs(5), t2)
        .await
        .expect("t2 must not block on cat2")
        .expect("t2 join");
    assert!(
        matches!(t2_res, Err(DomainError::Conflict { .. })),
        "expected Conflict when before.category_id changed concurrently, got {t2_res:?}"
    );

    shopping::delete_category(
        &mut tx1,
        household.household_id,
        cat2.id,
        now + Duration::seconds(4),
    )
    .await
    .expect("delete_category(cat2) must succeed cleanly");
    tx1.commit().await.expect("tx1 commit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recurring_task_reminders_preserved_remind_at_cleared_and_restored_on_undo_and_reopen() {
    use tasklerq::domain::models::ItemReminderMode;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let now = Utc::now().trunc_subsecs(0);
    let remind_at = now + Duration::hours(1);

    let mut input = support::new_item(household.tasks_list_id, "Полить цветы");
    input.due_at = Some(now + Duration::hours(2));
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Daily, vec![]));
    input.reminder_mode = Some(ItemReminderMode::Custom);
    input.reminder_offsets = Some(vec![60, 15]);
    input.remind_at = Some(remind_at);
    let created =
        support::create_item(&db.pool, &household, household.tasks_list_id, &actor, input).await;
    let now = created.created_at;
    assert_eq!(created.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(created.reminder_offsets, Some(vec![60, 15]));
    assert_eq!(created.remind_at, Some(remind_at));

    let mut conn = db.pool.acquire().await.expect("connection");
    let advanced = items::complete(
        &mut conn,
        household.household_id,
        &actor,
        created.id,
        Some(created.version),
        "Europe/Moscow",
        now + Duration::minutes(1),
    )
    .await
    .expect("complete recurring");
    assert_eq!(advanced.status, ItemStatus::Open);
    assert_eq!(advanced.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(advanced.reminder_offsets, Some(vec![60, 15]));
    assert_eq!(
        advanced.remind_at, None,
        "remind_at must be cleared on recurring advance"
    );

    // undo_last восстанавливает все 3 поля (включая remind_at).
    let undone = items::undo_last(
        &mut conn,
        household.household_id,
        &actor,
        created.id,
        now + Duration::minutes(2),
    )
    .await
    .expect("undo_last");
    assert_eq!(undone.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(undone.reminder_offsets, Some(vec![60, 15]));
    assert_eq!(undone.remind_at, Some(remind_at));

    // Повторно завершаем и откатываем через revert_completion (restore_snapshot).
    let advanced2 = items::complete(
        &mut conn,
        household.household_id,
        &actor,
        created.id,
        Some(undone.version),
        "Europe/Moscow",
        now + Duration::minutes(3),
    )
    .await
    .expect("complete recurring again");
    assert_eq!(advanced2.remind_at, None);

    let latest = items::completions::latest_for_item(&mut conn, household.household_id, created.id)
        .await
        .expect("latest completion")
        .expect("completion exists");
    let reverted = items::revert_completion(
        &mut conn,
        household.household_id,
        &actor,
        created.id,
        latest.completion.event_id,
        now + Duration::minutes(4),
    )
    .await
    .expect("revert_completion");
    assert_eq!(reverted.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(reverted.reminder_offsets, Some(vec![60, 15]));
    assert_eq!(reverted.remind_at, Some(remind_at));

    // Исторический снимок без ключей reminder_* корректно открывается через reopen.
    let mut single = support::new_item(household.tasks_list_id, "Историческая задача");
    single.due_date = Some(date(2026, 11, 10));
    let single = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        single,
    )
    .await;
    let done = items::complete(
        &mut conn,
        household.household_id,
        &actor,
        single.id,
        Some(single.version),
        "Europe/Moscow",
        now + Duration::minutes(5),
    )
    .await
    .expect("complete single");
    sqlx::query(
        "UPDATE item_events
         SET payload = jsonb_set(
             payload,
             '{before}',
             (payload->'before') - 'reminder_mode' - 'reminder_offsets' - 'remind_at'
         )
         WHERE item_id = $1 AND event_type = 'completed'",
    )
    .bind(single.id)
    .execute(&mut *conn)
    .await
    .expect("strip reminder fields from historical snapshot");
    let reopened = items::reopen(
        &mut conn,
        household.household_id,
        &actor,
        done.id,
        Some(done.version),
        now + Duration::minutes(6),
    )
    .await
    .expect("reopen from historical snapshot");
    assert_eq!(reopened.status, ItemStatus::Open);
    assert_eq!(reopened.reminder_mode, ItemReminderMode::Default);
    assert_eq!(reopened.reminder_offsets, None);
    assert_eq!(reopened.remind_at, None);
}
