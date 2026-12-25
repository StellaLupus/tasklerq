//! Комплексные интеграционные тесты OpenSpec `0027-flexible-reminders`.
//!
//! Покрывает все 6 групп сценариев:
//! 1. Расписание смещений, вседневные `#d0`/`#d1`, legacy-ключи `0032→0033`,
//!    мастер-выключатель `reminders_enabled` и порог `reminder_min_priority`.
//! 2. `urgent_bypass_quiet_hours`, `ReleaseMode::UrgentBypass`, повышение
//!    приоритета до `Urgent` и мультипольный HTTP `PATCH`.
//! 3. Повторы по просроченным задачам (`4|12|24` ч, лимит `1..=3`, UTC+14,
//!    анти-шторм, изоляция snooze по пользователю, сдвиг по `sent_at`).
//! 4. Сводки: `saved_views`, `digest_skip_empty` и вечерняя сводка `#evening`.
//! 5. Per-item `reminder_mode`/`reminder_offsets`/`remind_at`, карточка,
//!    редактор (`Step::Reminder` + `Step::RemindAtText`), `switch_list`,
//!    `DraftItem`, повторяющиеся задачи/события (`complete`/`reopen`/`undo`).
//! 6. 4 кнопки snooze с пользовательским `all_day_time`, `batch_snooze` на
//!    `Mute`, REST API `/api/v1/members/{id}/notifications` + rollback
//!    `0033→0032→0033`, `retention`, `admin::export` и конкурентный RMW.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::{DateTime, Duration, Timelike, Utc};
use chrono_tz::Tz;
use serde_json::{Value, json};
use sqlx::PgPool;
use tasklerq::admin;
use tasklerq::config::{RetentionConfig, TenancyMode};
use tasklerq::domain::models::{
    Field, Item, ItemPatch, ItemPriority, ItemReminderMode, ListKind, RecurrenceFreq,
};
use tasklerq::domain::search::{FilterSpec, SavedViewScope, StatusQuery};
use tasklerq::domain::settings::{NotificationSettings, NotificationSettingsUpdate, ProfileUpdate};
use tasklerq::http::router::{AppState, build_router};
use tasklerq::jobs::digest::digest_occurrence_key;
use tasklerq::jobs::retention;
use tasklerq::jobs::scheduler::{
    all_day_eve_occurrence_key, all_day_in_day_occurrence_key, all_day_occurrence_key,
    evening_digest_occurrence_key, occurrence_key, overdue_all_day_occurrence_key,
    overdue_timed_occurrence_key, remind_at_occurrence_key, snooze_origin,
    timed_offset_occurrence_key,
};
use tasklerq::security_audit::Audit;
use tasklerq::storage::repositories::{items, lists, saved_views, users};
use tasklerq::telegram::bot::model::Action;
use tasklerq::telegram::callbacks::{self, NewToken, Scope};
use uuid::Uuid;

use crate::support;
use crate::support::notifications::{
    create_task, deferred_reminder, domain_ticker, household_for, insert_delivery,
    insert_digest_delivery, local_today, local_utc, onboarded, open_notifications, outbox_messages,
    quiet_settings, scheduler, set_notifications, tick_and_deliver,
};
use crate::support::telegram::{Harness, buttons};

// ---------------------------------------------------------------------------
// Компактные локальные хелперы
// ---------------------------------------------------------------------------

async fn create_event(
    pool: &PgPool,
    household: &support::TestHousehold,
    title: &str,
    due_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
) -> Item {
    let mut item = support::new_item(household.events_list_id, title);
    item.due_at = Some(due_at);
    item.end_at = Some(end_at);
    item.assignee_user_id = Some(household.owner_id);
    support::create_item(
        pool,
        household,
        household.events_list_id,
        &household.owner(),
        item,
    )
    .await
}

async fn delivery_keys_and_statuses(
    pool: &PgPool,
    user_id: Uuid,
    item_id: Uuid,
) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT kind::text, occurrence_key, status::text
         FROM notification_deliveries
         WHERE user_id = $1 AND item_id = $2
         ORDER BY created_at, id",
    )
    .bind(user_id)
    .bind(item_id)
    .fetch_all(pool)
    .await
    .expect("deliveries")
}

#[allow(clippy::too_many_arguments)]
async fn insert_sent_outbox_delivery(
    pool: &PgPool,
    household_id: Uuid,
    user_id: Uuid,
    chat_id: i64,
    item_id: Uuid,
    kind: &str,
    occurrence_key: &str,
    origin_key: Option<&str>,
    scheduled_at: DateTime<Utc>,
    sent_at: DateTime<Utc>,
) -> Uuid {
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload, status, created_at, sent_at)
         VALUES ($1, 'message', '{\"html\":\"sent\"}'::jsonb, 'sent', $2, $2)
         RETURNING seq",
    )
    .bind(chat_id)
    .bind(sent_at)
    .fetch_one(pool)
    .await
    .expect("outbox row");

    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, origin_key, kind,
             status, scheduled_at, deferred, outbox_seq, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7::notification_kind,
                 'sent', $8, false, $9, $8, $10)",
    )
    .bind(id)
    .bind(household_id)
    .bind(user_id)
    .bind(item_id)
    .bind(occurrence_key)
    .bind(origin_key)
    .bind(kind)
    .bind(scheduled_at)
    .bind(seq)
    .bind(sent_at)
    .execute(pool)
    .await
    .expect("sent delivery");
    id
}

async fn issue_notice_token(
    pool: &PgPool,
    bot: &Harness,
    household_id: Uuid,
    action: Action,
) -> String {
    let specs = [NewToken {
        telegram_user_id: bot.chat,
        household_id: Some(household_id),
        scope: Scope::Notice,
        action: action.name(),
        payload: serde_json::to_value(&action).expect("payload"),
        version: action.version(),
    }];
    let mut conn = pool.acquire().await.expect("conn");
    callbacks::issue_many(&mut conn, &specs, bot.now)
        .await
        .expect("token")
        .remove(0)
}

async fn user_chat_id(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT telegram_chat_id FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("chat id")
}

// ===========================================================================
// Группа 1. Расписание смещений, вседневные, legacy и приоритеты
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offsets_up_to_seven_days_separate_events_and_single_nearest_on_creation() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let chat = user_chat_id(&db.pool, household.owner_id).await;
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "reminders_enabled": true,
            "digest_enabled": false,
            "quiet_hours_enabled": false,
            "task_reminder_offsets": [10080, 1440, 60],
            "event_reminder_offsets": [30],
            "lead_minutes": 60
        }),
    )
    .await;

    let base = support::utc(2026, 11, 20, 12, 0);
    let task = create_task(&db.pool, &household, "Оплатить налог", base, None).await;
    let event = create_event(
        &db.pool,
        &household,
        "Приём у врача",
        base,
        base + Duration::hours(1),
    )
    .await;

    // 1. За 7 дней (10080 мин): срабатывает только задача (#m10080), событие не трогается.
    scheduler(&db.pool)
        .tick(base - Duration::minutes(10080))
        .await
        .expect("tick 7d");
    // 2. За 1 день (1440 мин): второе смещение задачи (#m1440).
    scheduler(&db.pool)
        .tick(base - Duration::minutes(1440))
        .await
        .expect("tick 1d");
    // 3. За 1 час (60 мин): третье смещение задачи (#m60).
    scheduler(&db.pool)
        .tick(base - Duration::minutes(60))
        .await
        .expect("tick 1h");
    // 4. За 30 мин: смещение события (#m30).
    scheduler(&db.pool)
        .tick(base - Duration::minutes(30))
        .await
        .expect("tick 30m");

    let task_rows = delivery_keys_and_statuses(&db.pool, household.owner_id, task.id).await;
    assert_eq!(
        task_rows,
        vec![
            (
                "reminder".into(),
                timed_offset_occurrence_key(base, 10080),
                "sent".into()
            ),
            (
                "reminder".into(),
                timed_offset_occurrence_key(base, 1440),
                "sent".into()
            ),
            (
                "reminder".into(),
                timed_offset_occurrence_key(base, 60),
                "sent".into()
            ),
        ]
    );

    let event_rows = delivery_keys_and_statuses(&db.pool, household.owner_id, event.id).await;
    assert_eq!(
        event_rows,
        vec![(
            "reminder".into(),
            timed_offset_occurrence_key(base, 30),
            "sent".into()
        )]
    );

    let msgs = outbox_messages(&db.pool, chat).await;
    assert!(msgs.iter().any(|m| m.contains("Через 7 дн")), "{msgs:?}");
    assert!(msgs.iter().any(|m| m.contains("Через 1 дн")), "{msgs:?}");
    assert!(msgs.iter().any(|m| m.contains("Через 1 ч")), "{msgs:?}");
    assert!(msgs.iter().any(|m| m.contains("Через 30 мин")), "{msgs:?}");

    // 5. Задача, созданная внутри сразу нескольких порогов (за 20 мин при [10080, 1440, 60]),
    // планирует ровно ОДНО ближайшее прошедшее смещение (#m60), без спама тремя.
    let tight_due = base + Duration::days(2);
    let tight_task = create_task(&db.pool, &household, "Срочный звонок", tight_due, None).await;
    scheduler(&db.pool)
        .tick(tight_due - Duration::minutes(20))
        .await
        .expect("tick tight");
    let tight_rows = delivery_keys_and_statuses(&db.pool, household.owner_id, tight_task.id).await;
    assert_eq!(
        tight_rows,
        vec![(
            "reminder".into(),
            timed_offset_occurrence_key(tight_due, 60),
            "sent".into()
        )],
        "creating task inside multiple thresholds must plan only 1 nearest offset"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_day_d0_d1_and_custom_ge_1440() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let msk = chrono_tz::Europe::Moscow;
    let due_date = support::date(2026, 11, 25);

    // 1. Default: all_day_eve_enabled = true → #d1 накануне в 20:00 и #d0 в 09:00.
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "reminders_enabled": true,
            "digest_enabled": false,
            "quiet_hours_enabled": false,
            "all_day_time": "09:00",
            "all_day_eve_enabled": true,
            "all_day_eve_time": "20:00"
        }),
    )
    .await;
    let mut default_item = support::new_item(household.tasks_list_id, "Подать показания");
    default_item.due_date = Some(due_date);
    default_item.assignee_user_id = Some(household.owner_id);
    let default_task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        default_item,
    )
    .await;

    let eve_at = local_utc(msk, due_date - Duration::days(1), 20, 0);
    let day_at = local_utc(msk, due_date, 9, 0);
    scheduler(&db.pool).tick(eve_at).await.expect("tick eve");
    scheduler(&db.pool).tick(day_at).await.expect("tick day");

    let rows = delivery_keys_and_statuses(&db.pool, household.owner_id, default_task.id).await;
    assert_eq!(
        rows,
        vec![
            (
                "reminder".into(),
                all_day_eve_occurrence_key(due_date),
                "sent".into()
            ),
            (
                "reminder".into(),
                all_day_in_day_occurrence_key(due_date),
                "sent".into()
            ),
        ]
    );

    // 2. all_day_eve_enabled = false, но Custom >= 1440 включает #d1, а Custom [60] — нет.
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "reminders_enabled": true,
            "digest_enabled": false,
            "quiet_hours_enabled": false,
            "all_day_time": "09:00",
            "all_day_eve_enabled": false,
            "all_day_eve_time": "20:00"
        }),
    )
    .await;
    let next_date = due_date + Duration::days(2);
    let mut custom_ge = support::new_item(household.tasks_list_id, "Custom с 1440");
    custom_ge.due_date = Some(next_date);
    custom_ge.assignee_user_id = Some(household.owner_id);
    custom_ge.reminder_mode = Some(ItemReminderMode::Custom);
    custom_ge.reminder_offsets = Some(vec![1440, 60]);
    let custom_ge_task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        custom_ge,
    )
    .await;

    let mut custom_lt = support::new_item(household.tasks_list_id, "Custom только 60");
    custom_lt.due_date = Some(next_date);
    custom_lt.assignee_user_id = Some(household.owner_id);
    custom_lt.reminder_mode = Some(ItemReminderMode::Custom);
    custom_lt.reminder_offsets = Some(vec![60]);
    let custom_lt_task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        custom_lt,
    )
    .await;

    let next_eve = local_utc(msk, next_date - Duration::days(1), 20, 0);
    scheduler(&db.pool)
        .tick(next_eve)
        .await
        .expect("tick custom eve");

    let ge_rows = delivery_keys_and_statuses(&db.pool, household.owner_id, custom_ge_task.id).await;
    assert_eq!(
        ge_rows,
        vec![(
            "reminder".into(),
            all_day_eve_occurrence_key(next_date),
            "sent".into()
        )]
    );
    let lt_rows = delivery_keys_and_statuses(&db.pool, household.owner_id, custom_lt_task.id).await;
    assert!(
        lt_rows.is_empty(),
        "Custom < 1440 must not plan #d1: {lt_rows:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_keys_0032_to_0033_pending_survives_sent_dedups_cancelled_allows() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let chat = user_chat_id(&db.pool, household.owner_id).await;
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "reminders_enabled": true,
            "digest_enabled": false,
            "quiet_hours_enabled": false,
            "task_reminder_offsets": [60, 15],
            "lead_minutes": 15
        }),
    )
    .await;

    let due = support::utc(2026, 11, 22, 12, 0);
    // A. pending legacy key выживает и доставляется без дубля #m60/#m15.
    let t_pending = create_task(&db.pool, &household, "Legacy pending", due, None).await;
    insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        t_pending.id,
        "reminder",
        &occurrence_key(due),
        due - Duration::minutes(15),
        false,
    )
    .await;

    // B. sent legacy key (отправлен за 50 мин до due) дедуплицирует #m60, но позволяет #m15.
    let t_sent = create_task(&db.pool, &household, "Legacy sent", due, None).await;
    insert_sent_outbox_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        chat,
        t_sent.id,
        "reminder",
        &occurrence_key(due),
        None,
        due - Duration::minutes(60),
        due - Duration::minutes(50),
    )
    .await;

    // C. cancelled legacy key НЕ блокирует планирование нового #m60.
    let t_cancelled = create_task(&db.pool, &household, "Legacy cancelled", due, None).await;
    let cancelled_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        t_cancelled.id,
        "reminder",
        &occurrence_key(due),
        due - Duration::minutes(60),
        false,
    )
    .await;
    sqlx::query("UPDATE notification_deliveries SET status = 'cancelled' WHERE id = $1")
        .bind(cancelled_id)
        .execute(&db.pool)
        .await
        .expect("cancel legacy");

    // D. sent legacy all-day key дедуплицирует #d0.
    let msk = chrono_tz::Europe::Moscow;
    let d_date = support::date(2026, 11, 22);
    let mut all_day = support::new_item(household.tasks_list_id, "Legacy all-day");
    all_day.due_date = Some(d_date);
    all_day.assignee_user_id = Some(household.owner_id);
    let t_allday = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        all_day,
    )
    .await;
    let d_at = local_utc(msk, d_date, 9, 0);
    insert_sent_outbox_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        chat,
        t_allday.id,
        "reminder",
        &all_day_occurrence_key(d_date),
        None,
        d_at,
        d_at,
    )
    .await;

    // Тик за 45 мин до due:
    // - t_pending: legacy всё ещё pending (scheduled на -15м), новых #m60 нет;
    // - t_sent: #m60 дедуплицирован (sent_at = -50m >= -60m);
    // - t_cancelled: планируется и отправляется #m60!
    scheduler(&db.pool)
        .tick(due - Duration::minutes(45))
        .await
        .expect("tick -45m");

    let pending_rows = delivery_keys_and_statuses(&db.pool, household.owner_id, t_pending.id).await;
    assert_eq!(
        pending_rows,
        vec![("reminder".into(), occurrence_key(due), "pending".into())]
    );

    let sent_rows_45 = delivery_keys_and_statuses(&db.pool, household.owner_id, t_sent.id).await;
    assert_eq!(
        sent_rows_45,
        vec![("reminder".into(), occurrence_key(due), "sent".into())]
    );

    let cancelled_rows =
        delivery_keys_and_statuses(&db.pool, household.owner_id, t_cancelled.id).await;
    assert!(
        cancelled_rows
            .iter()
            .any(|(_, k, s)| k == &timed_offset_occurrence_key(due, 60) && s == "sent"),
        "cancelled legacy key must not block new #m60: {cancelled_rows:?}"
    );

    // Тик за 15 мин до due: t_pending legacy доставляется, t_sent получает #m15.
    scheduler(&db.pool)
        .tick(due - Duration::minutes(15))
        .await
        .expect("tick -15m");
    let pending_after =
        delivery_keys_and_statuses(&db.pool, household.owner_id, t_pending.id).await;
    assert_eq!(
        pending_after,
        vec![("reminder".into(), occurrence_key(due), "sent".into())]
    );
    let sent_after = delivery_keys_and_statuses(&db.pool, household.owner_id, t_sent.id).await;
    assert!(
        sent_after
            .iter()
            .any(|(_, k, s)| k == &timed_offset_occurrence_key(due, 15) && s == "sent"),
        "sent legacy at -50m must allow later #m15: {sent_after:?}"
    );

    // Тик на all-day: #d0 не создаётся поверх sent legacy date:.
    scheduler(&db.pool)
        .tick(d_at + Duration::minutes(5))
        .await
        .expect("tick all-day");
    let allday_rows = delivery_keys_and_statuses(&db.pool, household.owner_id, t_allday.id).await;
    assert_eq!(
        allday_rows,
        vec![(
            "reminder".into(),
            all_day_occurrence_key(d_date),
            "sent".into()
        )]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reminders_enabled_master_switch_and_min_priority_filtering() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = support::utc(2026, 11, 23, 10, 0);

    // 1. reminders_enabled = false — мастер-выключатель: блокирует даже Custom, remind_at и #overdue:.
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "reminders_enabled": false,
            "digest_enabled": false,
            "quiet_hours_enabled": false,
            "overdue_repeat_enabled": true,
            "overdue_repeat_hours": 4
        }),
    )
    .await;

    let mut custom_task = support::new_item(household.tasks_list_id, "Custom выкл");
    custom_task.due_at = Some(now + Duration::minutes(10));
    custom_task.assignee_user_id = Some(household.owner_id);
    custom_task.reminder_mode = Some(ItemReminderMode::Custom);
    custom_task.reminder_offsets = Some(vec![15]);
    custom_task.remind_at = Some(now - Duration::minutes(1));
    let t_custom = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        custom_task,
    )
    .await;

    let t_overdue = create_task(
        &db.pool,
        &household,
        "Просрочено выкл",
        now - Duration::hours(5),
        None,
    )
    .await;

    scheduler(&db.pool).tick(now).await.expect("tick disabled");
    assert!(
        delivery_keys_and_statuses(&db.pool, household.owner_id, t_custom.id)
            .await
            .is_empty()
    );
    assert!(
        delivery_keys_and_statuses(&db.pool, household.owner_id, t_overdue.id)
            .await
            .is_empty()
    );

    // 2. reminder_min_priority = high:
    // - обычная задача Normal фильтруется;
    // - High проходит;
    // - Low с Custom проходит;
    // - Low с remind_at проходит (только at:);
    // - событие (ListKind::Events) НЕ затрагивается порогом приоритета.
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "reminders_enabled": true,
            "digest_enabled": false,
            "quiet_hours_enabled": false,
            "reminder_min_priority": "high",
            "task_reminder_offsets": [15],
            "lead_minutes": 15
        }),
    )
    .await;

    let due = now + Duration::minutes(10);
    let t_normal = create_task(&db.pool, &household, "Обычная", due, None).await;

    let mut high_in = support::new_item(household.tasks_list_id, "Важная");
    high_in.priority = ItemPriority::High;
    high_in.due_at = Some(due);
    high_in.assignee_user_id = Some(household.owner_id);
    let t_high = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        high_in,
    )
    .await;

    let mut low_custom_in = support::new_item(household.tasks_list_id, "Низкая Custom");
    low_custom_in.priority = ItemPriority::Low;
    low_custom_in.due_at = Some(due);
    low_custom_in.assignee_user_id = Some(household.owner_id);
    low_custom_in.reminder_mode = Some(ItemReminderMode::Custom);
    low_custom_in.reminder_offsets = Some(vec![15]);
    let t_low_custom = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        low_custom_in,
    )
    .await;

    let mut low_at_in = support::new_item(household.tasks_list_id, "Низкая remind_at");
    low_at_in.priority = ItemPriority::Low;
    low_at_in.due_at = Some(due);
    low_at_in.assignee_user_id = Some(household.owner_id);
    low_at_in.remind_at = Some(now - Duration::minutes(1));
    let t_low_at = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        low_at_in,
    )
    .await;

    let ev = create_event(
        &db.pool,
        &household,
        "Событие",
        due,
        due + Duration::hours(1),
    )
    .await;

    scheduler(&db.pool).tick(now).await.expect("tick priority");

    assert!(
        delivery_keys_and_statuses(&db.pool, household.owner_id, t_normal.id)
            .await
            .is_empty(),
        "normal task must be filtered out by reminder_min_priority=high"
    );
    assert_eq!(
        delivery_keys_and_statuses(&db.pool, household.owner_id, t_high.id)
            .await
            .len(),
        1
    );
    assert_eq!(
        delivery_keys_and_statuses(&db.pool, household.owner_id, t_low_custom.id)
            .await
            .len(),
        1,
        "Custom must override reminder_min_priority"
    );
    let low_at_rows = delivery_keys_and_statuses(&db.pool, household.owner_id, t_low_at.id).await;
    assert_eq!(
        low_at_rows,
        vec![(
            "reminder".into(),
            remind_at_occurrence_key(now - Duration::minutes(1)),
            "sent".into()
        )],
        "remind_at must override reminder_min_priority while default offset stays filtered"
    );
    assert_eq!(
        delivery_keys_and_statuses(&db.pool, household.owner_id, ev.id)
            .await
            .len(),
        1,
        "events must not be filtered by reminder_min_priority"
    );
}

// ===========================================================================
// Группа 2. `urgent_bypass_quiet_hours` и выпуск
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn urgent_bypass_immediate_delivery_exclusions_and_promotion() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let msk = chrono_tz::Europe::Moscow;
    let day = support::date(2026, 11, 24);
    let night_23 = local_utc(msk, day, 23, 0);
    let quiet_end = local_utc(msk, day + Duration::days(1), 8, 0);

    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "reminders_enabled": true,
            "digest_enabled": true,
            "digest_time": "23:00",
            "quiet_hours_enabled": true,
            "quiet_start": "22:00",
            "quiet_end": "08:00",
            "urgent_bypass_quiet_hours": true,
            "task_reminder_offsets": [15],
            "lead_minutes": 15
        }),
    )
    .await;

    let due = night_23 + Duration::minutes(10);
    let mut u_rem = support::new_item(household.tasks_list_id, "Срочное напоминание");
    u_rem.priority = ItemPriority::Urgent;
    u_rem.due_at = Some(due);
    u_rem.assignee_user_id = Some(household.owner_id);
    let u_rem = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        u_rem,
    )
    .await;

    let mut u_snooze = support::new_item(household.tasks_list_id, "Срочный snooze");
    u_snooze.priority = ItemPriority::Urgent;
    u_snooze.due_at = Some(due);
    u_snooze.assignee_user_id = Some(household.owner_id);
    let u_snooze = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        u_snooze,
    )
    .await;
    insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        u_snooze.id,
        "snooze",
        &format!("snooze:{}", night_23.timestamp()),
        night_23,
        false,
    )
    .await;

    let mut u_assign = support::new_item(household.tasks_list_id, "Срочное назначение");
    u_assign.priority = ItemPriority::Urgent;
    u_assign.assignee_user_id = Some(household.owner_id);
    let u_assign = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.member(),
        u_assign,
    )
    .await;
    insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        u_assign.id,
        "assignment",
        &format!("assign:{}", u_assign.id),
        night_23,
        false,
    )
    .await;

    let mut u_batched = support::new_item(household.tasks_list_id, "Пакетное назначение");
    u_batched.priority = ItemPriority::Urgent;
    u_batched.assignee_user_id = Some(household.owner_id);
    let u_batched = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.member(),
        u_batched,
    )
    .await;
    let batched_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        u_batched.id,
        "assignment",
        &format!("assign:{}", u_batched.id),
        night_23,
        false,
    )
    .await;
    sqlx::query("UPDATE notification_deliveries SET batched = true WHERE id = $1")
        .bind(batched_id)
        .execute(&db.pool)
        .await
        .expect("mark batched");

    // Обычная задача: будет отложена на quiet_end, а затем повышена до Urgent.
    let normal_task = create_task(&db.pool, &household, "Повышенная задача", due, None).await;

    scheduler(&db.pool)
        .tick(night_23)
        .await
        .expect("night tick");

    // Срочные reminder, snooze и одиночный assignment ушли немедленно.
    for (label, id) in [
        ("urgent reminder", u_rem.id),
        ("urgent snooze", u_snooze.id),
        ("single urgent assignment", u_assign.id),
    ] {
        let rows = delivery_keys_and_statuses(&db.pool, household.owner_id, id).await;
        assert!(
            rows.iter().any(|(_, _, s)| s == "sent"),
            "{label} must be sent immediately in quiet hours: {rows:?}"
        );
    }

    // Batched urgent assignment, digest и normal reminder ждут quiet_end.
    let batched_state: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at FROM notification_deliveries WHERE id = $1",
    )
    .bind(batched_id)
    .fetch_one(&db.pool)
    .await
    .expect("batched state");
    assert_eq!(batched_state, ("pending".into(), true, quiet_end));

    let digest_state: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at FROM notification_deliveries
         WHERE user_id = $1 AND kind = 'digest'",
    )
    .bind(household.owner_id)
    .fetch_one(&db.pool)
    .await
    .expect("digest state");
    assert_eq!(digest_state, ("pending".into(), true, quiet_end));

    let normal_before: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at FROM notification_deliveries
         WHERE user_id = $1 AND item_id = $2 AND kind = 'reminder'",
    )
    .bind(household.owner_id)
    .bind(normal_task.id)
    .fetch_one(&db.pool)
    .await
    .expect("normal before");
    assert_eq!(normal_before, ("pending".into(), true, quiet_end));

    // Повышаем приоритет уже deferred-задачи до Urgent → следующий тик снимает deferred и доставляет немедленно.
    sqlx::query("UPDATE items SET priority = 'urgent'::item_priority WHERE id = $1")
        .bind(normal_task.id)
        .execute(&db.pool)
        .await
        .expect("promote to urgent");

    scheduler(&db.pool)
        .tick(night_23 + Duration::minutes(1))
        .await
        .expect("tick after promote");

    let normal_after: (String, bool) = sqlx::query_as(
        "SELECT status::text, deferred FROM notification_deliveries
         WHERE user_id = $1 AND item_id = $2 AND kind = 'reminder'",
    )
    .bind(household.owner_id)
    .bind(normal_task.id)
    .fetch_one(&db.pool)
    .await
    .expect("normal after");
    assert_eq!(normal_after, ("sent".into(), false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn urgent_bypass_release_mode_single_and_batch_with_banner_and_future_snooze() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let msk = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, msk);
    let at = local_utc(msk, day, 6, 0);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, true).await;

    let due = local_utc(msk, day, 9, 0);
    let release_at = local_utc(msk, day, 8, 0);

    // 1. 1 срочная → одиночное сообщение + баннер ДО выпущенного уведомления.
    let u1 = create_task(&db.pool, &household, "Срочная одна", due, None).await;
    sqlx::query("UPDATE items SET priority = 'urgent'::item_priority WHERE id = $1")
        .bind(u1.id)
        .execute(&db.pool)
        .await
        .expect("u1 urgent");
    let normal = create_task(&db.pool, &household, "Обычная ждёт", due, None).await;
    deferred_reminder(&db.pool, &household, u1.id, due, release_at).await;
    deferred_reminder(&db.pool, &household, normal.id, due, release_at).await;
    insert_digest_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        &digest_occurrence_key(day),
        release_at,
        true,
    )
    .await;

    open_notifications(&mut bot).await;
    bot.press("Настроить тихие часы").await;
    bot.press("Срочные обходят тихие часы: Вкл").await;

    let messages = bot.fake.messages(bot.chat);
    let banner_idx = messages
        .iter()
        .position(|(_, h)| h.contains("Срочные обходят тихие часы — накопилось 1 уведомление"))
        .expect("single banner");
    let u1_idx = messages
        .iter()
        .position(|(_, h)| h.contains("Срочная одна"))
        .expect("u1 released");
    assert!(banner_idx < u1_idx, "banner must precede released notice");
    assert!(
        !messages
            .iter()
            .any(|(_, h)| h.contains("Обычная ждёт") || h.contains("Доброе утро"))
    );

    // 2. Выключаем bypass, готовим 2 срочных + 1 будущий срочный snooze (at + 1h, deferred = true).
    bot.press("Срочные обходят тихие часы: Выкл").await;
    let u2 = create_task(&db.pool, &household, "Срочная два", due, None).await;
    let u3 = create_task(&db.pool, &household, "Срочная три", due, None).await;
    let u_future = create_task(&db.pool, &household, "Будущий срочный snooze", due, None).await;
    for id in [u2.id, u3.id, u_future.id] {
        sqlx::query("UPDATE items SET priority = 'urgent'::item_priority WHERE id = $1")
            .bind(id)
            .execute(&db.pool)
            .await
            .expect("urgent");
    }
    deferred_reminder(&db.pool, &household, u2.id, due, release_at).await;
    deferred_reminder(&db.pool, &household, u3.id, due, release_at).await;
    let future_snooze_at = at + Duration::hours(1);
    insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        u_future.id,
        "snooze",
        &format!("snooze:{}", future_snooze_at.timestamp()),
        release_at,
        true,
    )
    .await;

    bot.press("Срочные обходят тихие часы: Вкл").await;

    let messages2 = bot.fake.messages(bot.chat);
    let banner2_idx = messages2
        .iter()
        .position(|(_, h)| h.contains("Срочные обходят тихие часы — накопилось 2 уведомления"))
        .expect("batch banner");
    let batch_idx = messages2
        .iter()
        .position(|(_, h)| h.contains("Срочная два") && h.contains("Срочная три"))
        .expect("batch message with both urgent tasks");
    assert!(
        banner2_idx < batch_idx,
        "banner ({banner2_idx}) must precede batch ({batch_idx})"
    );
    assert!(
        !messages2
            .iter()
            .any(|(_, h)| h.contains("Будущий срочный snooze")),
        "future urgent snooze must not be released early"
    );

    let future_row: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at FROM notification_deliveries
         WHERE item_id = $1 AND kind = 'snooze'",
    )
    .bind(u_future.id)
    .fetch_one(&db.pool)
    .await
    .expect("future snooze row");
    assert_eq!(
        future_row,
        ("pending".into(), false, future_snooze_at),
        "future urgent snooze must restore its scheduled_at with deferred = false"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_patch_leaving_quiet_hours_with_bypass_releases_once_without_duplicates() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let chat = user_chat_id(&db.pool, household.owner_id).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;

    let msk = chrono_tz::Europe::Moscow;
    let day = support::date(2026, 11, 24);
    let night_23 = local_utc(msk, day, 23, 0);
    let morning_08 = local_utc(msk, day + Duration::days(1), 8, 0);
    quiet_settings(&db.pool, household.owner_id, false).await;

    let due = night_23 + Duration::minutes(10);
    let u = create_task(&db.pool, &household, "Срочно при выходе", due, None).await;
    sqlx::query("UPDATE items SET priority = 'urgent'::item_priority WHERE id = $1")
        .bind(u.id)
        .execute(&db.pool)
        .await
        .expect("urgent");
    let n = create_task(&db.pool, &household, "Обычно при выходе", due, None).await;
    deferred_reminder(&db.pool, &household, u.id, due, morning_08).await;
    deferred_reminder(&db.pool, &household, n.id, due, morning_08).await;

    let fixed_app = build_router(
        AppState::new(db.pool.clone(), Audit::new(db.pool.clone()))
            .with_clock(Arc::new(move || night_23)),
    );

    // Одновременный выход из тихих часов и включение urgent_bypass → ровно ОДИН Manual-выпуск без дублей.
    let (status, body) = support::request(
        &fixed_app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&token),
        Some(json!({
            "quiet_hours_enabled": false,
            "urgent_bypass_quiet_hours": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let msgs = outbox_messages(&db.pool, chat).await;
    assert_eq!(
        msgs.len(),
        1,
        "leaving quiet hours must produce a single Manual batch release without duplicates: {msgs:?}"
    );
    assert!(msgs[0].contains("Срочно при выходе") && msgs[0].contains("Обычно при выходе"));
}

// ===========================================================================
// Группа 3. Повторы по просроченным задачам
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overdue_repeats_intervals_lowering_max_and_utc_plus_14_all_day() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;

    // 1. Интервал 4 ч, лимит 3 → слоты #overdue:1 (+4h), #overdue:2 (+8h), при снижении max до 1
    // ожидающий #overdue:2 отменяется.
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "reminders_enabled": true,
            "digest_enabled": false,
            "quiet_hours_enabled": false,
            "overdue_repeat_enabled": true,
            "overdue_repeat_hours": 4,
            "overdue_repeat_max": 3
        }),
    )
    .await;

    let due = support::utc(2026, 11, 25, 10, 0);
    let task = create_task(&db.pool, &household, "Оплатить интернет", due, None).await;

    scheduler(&db.pool)
        .tick(due + Duration::hours(4))
        .await
        .expect("overdue 1");
    let rows1 = delivery_keys_and_statuses(&db.pool, household.owner_id, task.id).await;
    assert_eq!(
        rows1,
        vec![(
            "reminder".into(),
            overdue_timed_occurrence_key(due, 1),
            "sent".into()
        )]
    );

    // Создаём pending #overdue:2 и снижаем overdue_repeat_max до 1 → отменяется.
    insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        task.id,
        "reminder",
        &overdue_timed_occurrence_key(due, 2),
        due + Duration::hours(8),
        false,
    )
    .await;
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "reminders_enabled": true,
            "digest_enabled": false,
            "quiet_hours_enabled": false,
            "overdue_repeat_enabled": true,
            "overdue_repeat_hours": 4,
            "overdue_repeat_max": 1
        }),
    )
    .await;
    scheduler(&db.pool)
        .tick(due + Duration::hours(8))
        .await
        .expect("overdue 2 cancelled");

    let rows2 = delivery_keys_and_statuses(&db.pool, household.owner_id, task.id).await;
    assert!(
        rows2
            .iter()
            .any(|(_, k, s)| k == &overdue_timed_occurrence_key(due, 2) && s == "cancelled"),
        "lowering overdue_repeat_max must cancel pending #overdue:2: {rows2:?}"
    );

    // 2. Интервал 24 ч + верхняя граница лимита max = 3: отправляются #overdue:1..=3, а #overdue:4 не планируется.
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "reminders_enabled": true,
            "digest_enabled": false,
            "quiet_hours_enabled": false,
            "overdue_repeat_enabled": true,
            "overdue_repeat_hours": 24,
            "overdue_repeat_max": 3
        }),
    )
    .await;
    let due_24 = support::utc(2026, 11, 10, 10, 0);
    let task_24 = create_task(&db.pool, &household, "Интервал 24ч макс 3", due_24, None).await;
    for (hours, expected_count) in [
        (23, 0),
        (24, 1),
        (47, 1),
        (48, 2),
        (71, 2),
        (72, 3),
        (96, 3),
    ] {
        scheduler(&db.pool)
            .tick(due_24 + Duration::hours(hours))
            .await
            .expect("tick 24h");
        let count = delivery_keys_and_statuses(&db.pool, household.owner_id, task_24.id)
            .await
            .len();
        assert_eq!(
            count, expected_count,
            "at +{hours}h with 24h interval and max=3 expected {expected_count} deliveries"
        );
    }
    let rows_24 = delivery_keys_and_statuses(&db.pool, household.owner_id, task_24.id).await;
    assert_eq!(
        rows_24,
        vec![
            (
                "reminder".into(),
                overdue_timed_occurrence_key(due_24, 1),
                "sent".into()
            ),
            (
                "reminder".into(),
                overdue_timed_occurrence_key(due_24, 2),
                "sent".into()
            ),
            (
                "reminder".into(),
                overdue_timed_occurrence_key(due_24, 3),
                "sent".into()
            ),
        ],
        "24h interval with max=3 must send #overdue:1..=3 and never plan #overdue:4"
    );

    // 3. Вседневная просроченная задача в часовом поясе UTC+14 (Pacific/Kiritimati).
    let kiritimati: Tz = "Pacific/Kiritimati".parse().expect("tz");
    sqlx::query("UPDATE users SET timezone = 'Pacific/Kiritimati' WHERE id = $1")
        .bind(household.member_id)
        .execute(&db.pool)
        .await
        .expect("set tz");
    set_notifications(
        &db.pool,
        household.member_id,
        json!({
            "reminders_enabled": true,
            "digest_enabled": false,
            "quiet_hours_enabled": false,
            "all_day_time": "09:00",
            "overdue_repeat_enabled": true,
            "overdue_repeat_hours": 12,
            "overdue_repeat_max": 2
        }),
    )
    .await;

    // due_date = 2026-11-26; в UTC ещё 2026-11-26 19:00, но в UTC+14 уже 2026-11-27 09:00!
    let due_date = support::date(2026, 11, 26);
    let mut ad = support::new_item(household.tasks_list_id, "Вседневная UTC+14");
    ad.due_date = Some(due_date);
    ad.assignee_user_id = Some(household.member_id);
    let ad_task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.member(),
        ad,
    )
    .await;

    let kiritimati_next_morning = local_utc(kiritimati, due_date + Duration::days(1), 9, 0);
    assert_eq!(kiritimati_next_morning.date_naive(), due_date);
    scheduler(&db.pool)
        .tick(kiritimati_next_morning)
        .await
        .expect("tick utc+14");

    let ad_rows = delivery_keys_and_statuses(&db.pool, household.member_id, ad_task.id).await;
    assert_eq!(
        ad_rows,
        vec![(
            "reminder".into(),
            overdue_all_day_occurrence_key(due_date, 1),
            "sent".into()
        )]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overdue_anti_storm_snooze_isolation_shift_and_exclusions() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let owner_chat = user_chat_id(&db.pool, household.owner_id).await;

    for uid in [household.owner_id, household.member_id] {
        set_notifications(
            &db.pool,
            uid,
            json!({
                "reminders_enabled": true,
                "digest_enabled": false,
                "quiet_hours_enabled": false,
                "overdue_repeat_enabled": true,
                "overdue_repeat_hours": 12,
                "overdue_repeat_max": 3
            }),
        )
        .await;
    }

    let now = support::utc(2026, 11, 28, 12, 0);
    // 1. Анти-шторм: давно просроченная задача (10 дней назад) — планируется ровно 1 слот, без отката.
    let ancient_due = now - Duration::days(10);
    let ancient = create_task(&db.pool, &household, "Давно просрочено", ancient_due, None).await;
    scheduler(&db.pool).tick(now).await.expect("anti-storm 1");
    let rows1 = delivery_keys_and_statuses(&db.pool, household.owner_id, ancient.id).await;
    assert_eq!(
        rows1.len(),
        1,
        "anti-storm must plan only 1 slot: {rows1:?}"
    );

    // Через 6 ч (< 12 ч) второй слот не планируется.
    scheduler(&db.pool)
        .tick(now + Duration::hours(6))
        .await
        .expect("anti-storm 2");
    assert_eq!(
        delivery_keys_and_statuses(&db.pool, household.owner_id, ancient.id)
            .await
            .len(),
        1
    );

    // Проверка отсутствия отката scheduled_at назад шагом reschedule для pending-слота #overdue:2:
    // при sent #overdue:1 в `now` и repeat_hours = 12, pending #overdue:2 на `now + 12h` не должен
    // откатываться к базовому `ancient_due + 24h` при повторном тике до `now + 12h`.
    let pending_slot_at = now + Duration::hours(12);
    let pending_overdue_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        ancient.id,
        "reminder",
        &overdue_timed_occurrence_key(ancient_due, 2),
        pending_slot_at,
        false,
    )
    .await;
    scheduler(&db.pool)
        .tick(now + Duration::hours(7))
        .await
        .expect("reschedule guard tick");
    let after_reschedule: (String, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, scheduled_at FROM notification_deliveries WHERE id = $1",
    )
    .bind(pending_overdue_id)
    .fetch_one(&db.pool)
    .await
    .expect("pending overdue slot");
    assert_eq!(
        after_reschedule,
        ("pending".into(), pending_slot_at),
        "reschedule must not roll back pending overdue slot earlier than sent_at + repeat_hours"
    );

    // 2. Подавление активным snooze ТОЛЬКО этого пользователя + сдвиг по sent_at после snooze.
    let shared_due = now - Duration::hours(13);
    let mut shared_in = support::new_item(household.tasks_list_id, "Общая просроченная");
    shared_in.due_at = Some(shared_due);
    shared_in.assignee_user_id = None; // видна обоим участникам
    let shared = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        shared_in,
    )
    .await;

    // У owner активный pending snooze в будущем → его #overdue: подавлен, а member получает #overdue:1.
    insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        shared.id,
        "snooze",
        &format!("snooze:{}", (now + Duration::hours(2)).timestamp()),
        now + Duration::hours(2),
        false,
    )
    .await;

    scheduler(&db.pool)
        .tick(now)
        .await
        .expect("tick snooze isolation");
    let owner_overdue: Vec<_> = delivery_keys_and_statuses(&db.pool, household.owner_id, shared.id)
        .await
        .into_iter()
        .filter(|(k, _, _)| k == "reminder")
        .collect();
    assert!(
        owner_overdue.is_empty(),
        "owner overdue must be suppressed by own pending snooze: {owner_overdue:?}"
    );
    let member_overdue = delivery_keys_and_statuses(&db.pool, household.member_id, shared.id).await;
    assert_eq!(
        member_overdue,
        vec![(
            "reminder".into(),
            overdue_timed_occurrence_key(shared_due, 1),
            "sent".into()
        )],
        "other household member must still receive overdue repeat"
    );

    // Сдвиг следующего повтора по sent_at после доставленного snooze.
    let snooze_task_due = now - Duration::hours(20);
    let snooze_task =
        create_task(&db.pool, &household, "После snooze", snooze_task_due, None).await;
    let snooze_sent_at = now - Duration::hours(2);
    insert_sent_outbox_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        owner_chat,
        snooze_task.id,
        "snooze",
        &format!("snooze:{}", snooze_sent_at.timestamp()),
        Some(&snooze_origin(Some(snooze_task_due), None)),
        snooze_sent_at,
        snooze_sent_at,
    )
    .await;

    // Через 6 ч после snooze_sent_at (< 12 ч): повтор ещё не уходит.
    scheduler(&db.pool)
        .tick(snooze_sent_at + Duration::hours(6))
        .await
        .expect("before cooldown");
    let before_shift: Vec<_> =
        delivery_keys_and_statuses(&db.pool, household.owner_id, snooze_task.id)
            .await
            .into_iter()
            .filter(|(k, _, _)| k == "reminder")
            .collect();
    assert!(before_shift.is_empty(), "{before_shift:?}");

    // Через 12 ч после snooze_sent_at: повтор уходит.
    scheduler(&db.pool)
        .tick(snooze_sent_at + Duration::hours(12))
        .await
        .expect("after cooldown");
    let after_shift: Vec<_> =
        delivery_keys_and_statuses(&db.pool, household.owner_id, snooze_task.id)
            .await
            .into_iter()
            .filter(|(k, _, _)| k == "reminder")
            .collect();
    assert_eq!(after_shift.len(), 1, "{after_shift:?}");

    // 3. Нет повторов на событиях и на задачах с reminder_mode = Mute.
    let past_ev = create_event(
        &db.pool,
        &household,
        "Прошедшее событие",
        now - Duration::hours(20),
        now - Duration::hours(19),
    )
    .await;
    let mut muted_in = support::new_item(household.tasks_list_id, "Заглушённая просроченная");
    muted_in.due_at = Some(now - Duration::hours(20));
    muted_in.assignee_user_id = Some(household.owner_id);
    muted_in.reminder_mode = Some(ItemReminderMode::Mute);
    let muted = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        muted_in,
    )
    .await;

    scheduler(&db.pool)
        .tick(now)
        .await
        .expect("exclusions tick");
    assert!(
        delivery_keys_and_statuses(&db.pool, household.owner_id, past_ev.id)
            .await
            .is_empty()
    );
    assert!(
        delivery_keys_and_statuses(&db.pool, household.owner_id, muted.id)
            .await
            .is_empty()
    );
}

// ===========================================================================
// Группа 4. Сводки (`saved_views`, `digest_skip_empty`, вечерняя)
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_view_digest_pagination_events_labels_422_and_soft_degradation() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let msk = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, msk);
    let morning = local_utc(msk, day, 8, 30);
    bot.advance(morning - bot.now);

    // Добавим второго участника для проверки метки 👤 при DigestScope::Mine.
    let member_id = Uuid::now_v7();
    let member_tg = support::next_telegram_id();
    sqlx::query(
        "INSERT INTO users (
             id, household_id, telegram_user_id, telegram_chat_id, display_name,
             role, settings, created_at, updated_at
         ) VALUES ($1, $2, $3, $3, 'Борис', 'member', '{}'::jsonb, $4, $4)",
    )
    .bind(member_id)
    .bind(household.household_id)
    .bind(member_tg)
    .bind(morning)
    .execute(&db.pool)
    .await
    .expect("member");

    // 25 открытых задач (первая назначена Борису) + 1 прошедшее событие + 1 будущее событие.
    for idx in 1..=25 {
        let mut t = support::new_item(household.tasks_list_id, &format!("Вид задача {idx:02}"));
        t.due_at = Some(morning + Duration::hours(idx));
        t.assignee_user_id = Some(if idx == 1 {
            member_id
        } else {
            household.owner_id
        });
        support::create_item(
            &db.pool,
            &household,
            household.tasks_list_id,
            &household.owner(),
            t,
        )
        .await;
    }
    create_event(
        &db.pool,
        &household,
        "Прошедшее событие вида",
        morning - Duration::hours(5),
        morning - Duration::hours(4),
    )
    .await;
    create_event(
        &db.pool,
        &household,
        "Будущее событие вида",
        morning + Duration::hours(3),
        morning + Duration::hours(4),
    )
    .await;

    // Создаём совместимый сохранённый вид (due = None) и несовместимые виды.
    let mut conn = db.pool.acquire().await.expect("conn");
    let view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "Все дела",
        FilterSpec::default(),
        morning,
    )
    .await
    .expect("view");
    let shopping_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "Покупки вид",
        FilterSpec {
            list_kind: Some(ListKind::Shopping),
            ..FilterSpec::default()
        },
        morning,
    )
    .await
    .expect("shopping view");
    let done_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "Готовые вид",
        FilterSpec {
            status: StatusQuery::Done,
            ..FilterSpec::default()
        },
        morning,
    )
    .await
    .expect("done view");
    let checklist = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Checklist,
        "Сборы",
        morning,
    )
    .await
    .expect("checklist");
    let checklist_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "Чеклист вид",
        FilterSpec {
            list_id: Some(checklist.id),
            ..FilterSpec::default()
        },
        morning,
    )
    .await
    .expect("checklist view");
    let del_shop = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Shopping,
        "Удалённые покупки",
        morning,
    )
    .await
    .expect("del shop");
    let del_shop_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "Вид на удалённые покупки",
        FilterSpec {
            list_id: Some(del_shop.id),
            ..FilterSpec::default()
        },
        morning,
    )
    .await
    .expect("del shop view");
    sqlx::query("UPDATE lists SET deleted_at = $2 WHERE id = $1")
        .bind(del_shop.id)
        .bind(morning)
        .execute(&mut *conn)
        .await
        .expect("soft delete shopping list");
    drop(conn);

    // HTTP PATCH отклоняет 422 все несовместимые виды.
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);
    for bad_id in [
        shopping_view.id,
        done_view.id,
        checklist_view.id,
        del_shop_view.id,
    ] {
        let (status, _) = support::request(
            &app,
            Method::PATCH,
            &format!("/api/v1/members/{}/notifications", household.owner_id),
            Some(&token),
            Some(json!({ "digest_view_id": bad_id })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "bad view {bad_id}"
        );
    }

    // Привязываем совместимый вид при digest_scope = mine.
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "digest_enabled": true,
            "digest_time": "08:30",
            "digest_scope": "mine",
            "digest_view_id": view.id,
            "quiet_hours_enabled": false,
            "reminders_enabled": false
        }),
    )
    .await;

    tick_and_deliver(&mut bot, &db.pool, morning).await;
    let (digest_msg_id, digest_html) = bot.latest();
    assert!(digest_html.contains("Все дела"), "{digest_html}");
    assert!(
        digest_html.contains("…и ещё 6"),
        "25 tasks + 1 future event = 26, MAX_LINES=20 → '…и ещё 6':\n{digest_html}"
    );
    assert!(
        digest_html.contains("👤 Борис"),
        "saved view digest must keep assignee label even with DigestScope::Mine:\n{digest_html}"
    );
    assert!(
        digest_html.contains("Будущее событие вида"),
        "{digest_html}"
    );
    assert!(
        !digest_html.contains("Прошедшее событие вида"),
        "past event must be excluded when view due = None:\n{digest_html}"
    );

    // «Показать ещё» открывает Screen::SavedView.
    let more_data = buttons(&digest_html)
        .into_iter()
        .find(|(label, _)| label.contains("Показать ещё"))
        .expect("Показать ещё button")
        .1;
    bot.press_data(&more_data, digest_msg_id).await;
    bot.assert_screen_contains("Все дела");

    // Мягкая деградация при удалении вида:
    // 1) digest_sync не ломает уже доставленную сводку (сохраняет плоский вывод и метки 👤 Борис,
    //    убирает суффикс «· Все дела»);
    // 2) кнопка «Показать ещё» (как до digest_sync через Action::DigestMore, так и после него)
    //    откатывается на Screen::Mine («Мои задачи»).
    sqlx::query("DELETE FROM saved_views WHERE id = $1")
        .bind(view.id)
        .execute(&db.pool)
        .await
        .expect("delete view");

    let stale_digest_more = issue_notice_token(
        &db.pool,
        &bot,
        household.household_id,
        Action::DigestMore {
            view_id: view.id,
            fallback: Box::new(tasklerq::telegram::bot::model::Screen::Mine { page: 0 }),
        },
    )
    .await;
    bot.press_data(&stale_digest_more, digest_msg_id).await;
    let fallback_before_sync = bot.screen();
    assert!(
        fallback_before_sync.contains("Мои задачи"),
        "Action::DigestMore on deleted view before digest_sync must fall back to Screen::Mine: {fallback_before_sync}"
    );
    assert!(
        !fallback_before_sync.contains("не найден"),
        "deleted view must not show not-found error: {fallback_before_sync}"
    );

    tick_and_deliver(&mut bot, &db.pool, morning + Duration::minutes(1)).await;
    let degraded_digest = bot
        .fake
        .messages(bot.chat)
        .into_iter()
        .find(|(id, _)| *id == digest_msg_id)
        .expect("digest message still alive after view deletion")
        .1;
    assert!(
        degraded_digest.contains("👤 Борис"),
        "degraded saved-view digest must preserve assignee label:\n{degraded_digest}"
    );
    assert!(
        !degraded_digest.contains("· Все дела"),
        "degraded saved-view digest must drop deleted view suffix:\n{degraded_digest}"
    );

    let degraded_more = buttons(&degraded_digest)
        .into_iter()
        .find(|(label, _)| label.contains("Показать ещё"))
        .expect("degraded Показать ещё button")
        .1;
    bot.press_data(&degraded_more, digest_msg_id).await;
    let fallback_after_sync = bot.screen();
    assert!(
        fallback_after_sync.contains("Мои задачи"),
        "degraded digest Показать ещё must open Screen::Mine (Мои задачи): {fallback_after_sync}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn digest_skip_empty_preserves_previous_keeps_digest_sync_and_manual_ignores_it() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let msk = chrono_tz::Europe::Moscow;
    let day1 = local_today(&bot, msk);
    let morning1 = local_utc(msk, day1, 8, 30);
    bot.advance(morning1 - bot.now);

    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "digest_enabled": true,
            "digest_time": "08:30",
            "evening_digest_enabled": true,
            "evening_digest_time": "20:00",
            "digest_skip_empty": true,
            "quiet_hours_enabled": false,
            "reminders_enabled": false
        }),
    )
    .await;

    // День 1: есть 1 задача на 23:00 дня 1 (в 20:00 ещё НЕ просрочена!) и 1 открытая покупка.
    let task = create_task(
        &db.pool,
        &household,
        "Задача дня 1",
        local_utc(msk, day1, 23, 0),
        None,
    )
    .await;
    support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &household.owner(),
        support::new_item(household.shopping_list_id, "Молоко"),
    )
    .await;

    tick_and_deliver(&mut bot, &db.pool, morning1).await;
    let (day1_msg_id, day1_html) = bot.latest();
    assert!(day1_html.contains("Задача дня 1"), "{day1_html}");

    // Вечер дня 1: на завтра (day1+1) задач нет, просроченных нет (покупка не считается) →
    // вечерняя сводка пропускается без удаления утренней сводки.
    let evening1 = local_utc(msk, day1, 20, 0);
    tick_and_deliver(&mut bot, &db.pool, evening1).await;

    let evening_row: (String, Option<i64>, bool) = sqlx::query_as(
        "SELECT status::text, outbox_seq, dismissed_at IS NOT NULL
         FROM notification_deliveries
         WHERE user_id = $1 AND kind = 'digest' AND occurrence_key = $2",
    )
    .bind(household.owner_id)
    .bind(evening_digest_occurrence_key(day1))
    .fetch_one(&db.pool)
    .await
    .expect("skipped evening digest");
    assert_eq!(evening_row, ("sent".into(), None, true));

    // Утренняя сводка осталась жива в чате!
    assert!(
        bot.fake
            .messages(bot.chat)
            .iter()
            .any(|(id, _)| *id == day1_msg_id),
        "skipped digest must not delete previous delivered digest"
    );

    // Выполняем задачу дня 1 → digest_sync ДОЛЖЕН обновить утреннюю сводку (пропущенная вечерняя не блокирует sync).
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        items::complete(
            &mut conn,
            household.household_id,
            &household.owner(),
            task.id,
            Some(task.version),
            "Europe/Moscow",
            evening1 + Duration::minutes(1),
        )
        .await
        .expect("complete task");
    }
    let sync_stats = tick_and_deliver(&mut bot, &db.pool, evening1 + Duration::minutes(2)).await;
    assert_eq!(
        sync_stats.synced, 1,
        "digest_sync must redraw morning digest after skipped empty evening digest"
    );
    let synced_html = bot
        .fake
        .messages(bot.chat)
        .into_iter()
        .find(|(id, _)| *id == day1_msg_id)
        .expect("day1 digest still alive")
        .1;
    assert!(
        synced_html.contains("✅ Задача дня 1")
            && synced_html.contains("Выполнено 1 из 1")
            && !synced_html.contains("☐ Задача дня 1"),
        "digest_sync must mark task completed in morning digest:\n{synced_html}"
    );

    // Ручная кнопка «☀️ Сводка» игнорирует digest_skip_empty даже при 0 задач.
    let before_count = bot.fake.sent().len();
    bot.text("☀️ Сводка").await;
    assert!(
        bot.fake.sent().len() > before_count,
        "manual digest must ignore digest_skip_empty"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn evening_digest_works_without_morning_sections_labels_and_separate_cancel() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let msk = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, msk);
    let tomorrow = day + Duration::days(1);
    let evening = local_utc(msk, day, 20, 0);
    bot.advance(evening - bot.now);

    // Утренняя выключена, вечерняя включена.
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "digest_enabled": false,
            "evening_digest_enabled": true,
            "evening_digest_time": "20:00",
            "quiet_hours_enabled": false,
            "reminders_enabled": false
        }),
    )
    .await;

    // 1. Задача на завтра, событие на завтра, просроченная вчерашняя вседневная, сегодняшняя вседневная (не просрочена!).
    create_task(
        &db.pool,
        &household,
        "Завтрашняя задача",
        local_utc(msk, tomorrow, 11, 0),
        None,
    )
    .await;
    create_event(
        &db.pool,
        &household,
        "Завтрашнее событие",
        local_utc(msk, tomorrow, 15, 0),
        local_utc(msk, tomorrow, 16, 0),
    )
    .await;
    let mut overdue_ad = support::new_item(household.tasks_list_id, "Вчерашняя просрочка");
    overdue_ad.due_date = Some(day - Duration::days(1));
    overdue_ad.assignee_user_id = Some(household.owner_id);
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        overdue_ad,
    )
    .await;
    let mut today_ad = support::new_item(household.tasks_list_id, "Сегодняшняя вседневная");
    today_ad.due_date = Some(day);
    today_ad.assignee_user_id = Some(household.owner_id);
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        today_ad,
    )
    .await;

    tick_and_deliver(&mut bot, &db.pool, evening).await;
    let (_, html) = bot.latest();
    assert!(html.contains("🌙 На завтра"), "{html}");
    assert!(html.contains("Завтра"), "{html}");
    assert!(html.contains("Завтрашняя задача"), "{html}");
    assert!(html.contains("Завтрашнее событие"), "{html}");
    assert!(html.contains("Просрочено"), "{html}");
    assert!(html.contains("Вчерашняя просрочка"), "{html}");
    assert!(
        html.contains("вчера"),
        "overdue date label must be relative to `day` (вчера):\n{html}"
    );
    assert!(
        !html.contains("Сегодняшняя вседневная"),
        "today's all-day task must not appear in overdue section of evening digest:\n{html}"
    );

    // Раздельная отмена отложенных Morning vs Evening.
    let next_day = day + Duration::days(2);
    let deferred_morning_id = insert_digest_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        &digest_occurrence_key(next_day),
        local_utc(msk, next_day, 10, 0),
        true,
    )
    .await;
    let deferred_evening_id = insert_digest_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        &evening_digest_occurrence_key(next_day),
        local_utc(msk, next_day, 23, 0),
        true,
    )
    .await;

    // Отправляем тик, когда утренняя выключена, а вечерняя включена: отменяется только deferred Morning.
    scheduler(&db.pool)
        .tick(local_utc(msk, next_day, 10, 0))
        .await
        .expect("cancel morning only");

    let morning_status: String =
        sqlx::query_scalar("SELECT status::text FROM notification_deliveries WHERE id = $1")
            .bind(deferred_morning_id)
            .fetch_one(&db.pool)
            .await
            .expect("morning status");
    let evening_status: String =
        sqlx::query_scalar("SELECT status::text FROM notification_deliveries WHERE id = $1")
            .bind(deferred_evening_id)
            .fetch_one(&db.pool)
            .await
            .expect("evening status");
    assert_eq!(morning_status, "cancelled");
    assert_eq!(evening_status, "pending");
}

// ===========================================================================
// Группа 5. Per-item напоминания, карточка и редактор
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_item_remind_at_no_due_all_day_past_event_and_mute_cancels_snooze() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "reminders_enabled": true,
            "digest_enabled": false,
            "quiet_hours_enabled": false
        }),
    )
    .await;

    let now = support::utc(2026, 11, 29, 10, 0);

    // 1. Задача без срока с remind_at.
    let mut no_due = support::new_item(household.tasks_list_id, "Без срока с remind_at");
    no_due.assignee_user_id = Some(household.owner_id);
    no_due.remind_at = Some(now);
    let t_no_due = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        no_due,
    )
    .await;

    // 2. at: на вседневной задаче с due_date в другой день (не отменяется по in_window).
    let mut ad_at = support::new_item(household.tasks_list_id, "Вседневная с remind_at");
    ad_at.due_date = Some(support::date(2026, 12, 5));
    ad_at.assignee_user_id = Some(household.owner_id);
    ad_at.remind_at = Some(now);
    let t_ad_at = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        ad_at,
    )
    .await;

    // 3. Прошедшее событие с remind_at: НЕ планируется и не зацикливается pending ↔ cancelled.
    let mut past_ev = support::new_item(household.events_list_id, "Прошедшее с remind_at");
    past_ev.due_at = Some(now - Duration::hours(3));
    past_ev.end_at = Some(now - Duration::hours(2));
    past_ev.assignee_user_id = Some(household.owner_id);
    past_ev.remind_at = Some(now - Duration::minutes(10));
    let ev_past = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        past_ev,
    )
    .await;

    // 4. Перевод задачи в Mute отменяет pending snooze.
    let t_mute = create_task(
        &db.pool,
        &household,
        "Задача со snooze",
        now + Duration::hours(2),
        None,
    )
    .await;
    let snooze_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        t_mute.id,
        "snooze",
        &format!("snooze:{}", (now + Duration::hours(1)).timestamp()),
        now + Duration::hours(1),
        false,
    )
    .await;
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        items::update(
            &mut conn,
            household.household_id,
            &household.owner(),
            t_mute.id,
            t_mute.version,
            ItemPatch {
                reminder_mode: Field::Value(ItemReminderMode::Mute),
                ..ItemPatch::default()
            },
            "Europe/Moscow",
            now,
        )
        .await
        .expect("mute task");
    }

    scheduler(&db.pool).tick(now).await.expect("tick per-item");
    scheduler(&db.pool)
        .tick(now + Duration::minutes(1))
        .await
        .expect("second tick");

    assert_eq!(
        delivery_keys_and_statuses(&db.pool, household.owner_id, t_no_due.id).await,
        vec![(
            "reminder".into(),
            remind_at_occurrence_key(now),
            "sent".into()
        )]
    );
    assert_eq!(
        delivery_keys_and_statuses(&db.pool, household.owner_id, t_ad_at.id).await,
        vec![(
            "reminder".into(),
            remind_at_occurrence_key(now),
            "sent".into()
        )]
    );
    assert!(
        delivery_keys_and_statuses(&db.pool, household.owner_id, ev_past.id)
            .await
            .is_empty(),
        "past event with remind_at must not be planned"
    );
    let snooze_status: String =
        sqlx::query_scalar("SELECT status::text FROM notification_deliveries WHERE id = $1")
            .bind(snooze_id)
            .fetch_one(&db.pool)
            .await
            .expect("snooze status");
    assert_eq!(snooze_status, "cancelled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_item_http_validation_and_recurrence_complete_reopen_undo() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);
    let now = Utc::now();

    // 1. Строгий 422 на опечатки enum, Shopping/Checklist и Mute + remind_at.
    let checklist = {
        let mut conn = db.pool.acquire().await.expect("conn");
        lists::create(
            &mut conn,
            household.household_id,
            ListKind::Checklist,
            "Чек-лист HTTP",
            now,
        )
        .await
        .expect("checklist")
    };

    let (status, _) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({ "title": "Опечатка", "reminder_mode": "muted" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    for non_reminder_list in [household.shopping_list_id, checklist.id] {
        let (status, _) = support::request(
            &app,
            Method::POST,
            &format!("/api/v1/lists/{non_reminder_list}/items"),
            Some(&token),
            Some(json!({ "title": "Позиция", "remind_at": now + Duration::hours(1) })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    // PATCH на существующем элементе Checklist с полями напоминаний → 422.
    let checklist_item = support::create_item(
        &db.pool,
        &household,
        checklist.id,
        &household.owner(),
        support::new_item(checklist.id, "Пункт чек-листа"),
    )
    .await;
    let (status, _) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{}", checklist_item.id),
        Some(&token),
        Some(json!({ "reminder_mode": "mute" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Конфликт Mute",
            "reminder_mode": "mute",
            "remind_at": now + Duration::hours(1)
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // PATCH с опечаткой enum тоже 422.
    let t = create_task(
        &db.pool,
        &household,
        "Для PATCH",
        now + Duration::hours(2),
        None,
    )
    .await;
    let (status, _) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{}", t.id),
        Some(&token),
        Some(json!({ "reminder_mode": "customed" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // 2. Повторяющаяся задача: complete сохраняет custom и сбрасывает remind_at; reopen и undo восстанавливают все 3 поля.
    let expected_remind_at = support::utc(2026, 12, 26, 12, 0);
    let mut rec_task = support::new_item(household.tasks_list_id, "Повторяющаяся задача");
    rec_task.due_at = Some(now + Duration::hours(2));
    rec_task.recurrence = Some(support::recurrence(RecurrenceFreq::Daily, vec![]));
    rec_task.reminder_mode = Some(ItemReminderMode::Custom);
    rec_task.reminder_offsets = Some(vec![60, 15]);
    rec_task.remind_at = Some(expected_remind_at);
    let rec_task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        rec_task,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("conn");
    let action_now = Utc::now() + Duration::seconds(1);
    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        rec_task.id,
        Some(rec_task.version),
        "Europe/Moscow",
        action_now,
    )
    .await
    .expect("complete recurring");
    assert_eq!(completed.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(completed.reminder_offsets, Some(vec![60, 15]));
    assert_eq!(completed.remind_at, None);

    // undo_last восстанавливает все 3 поля (включая remind_at).
    let undone = items::undo_last(
        &mut conn,
        household.household_id,
        &household.owner(),
        rec_task.id,
        action_now + Duration::minutes(1),
    )
    .await
    .expect("undo_last");
    assert_eq!(undone.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(undone.reminder_offsets, Some(vec![60, 15]));
    assert_eq!(undone.remind_at, Some(expected_remind_at));

    // Повторное complete + revert_completion также восстанавливает все 3 поля.
    let completed2 = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        undone.id,
        Some(undone.version),
        "Europe/Moscow",
        action_now + Duration::minutes(2),
    )
    .await
    .expect("complete 2");
    assert_eq!(completed2.remind_at, None);
    let completion_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM item_events
         WHERE item_id = $1 AND event_type = 'completed'
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(completed2.id)
    .fetch_one(&mut *conn)
    .await
    .expect("completion event id");
    let reverted = items::revert_completion(
        &mut conn,
        household.household_id,
        &household.owner(),
        completed2.id,
        completion_id,
        action_now + Duration::minutes(3),
    )
    .await
    .expect("revert_completion");
    assert_eq!(reverted.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(reverted.reminder_offsets, Some(vec![60, 15]));
    assert_eq!(reverted.remind_at, Some(expected_remind_at));

    // Неповторяющаяся задача: complete → Done, затем items::reopen восстанавливает все 3 поля.
    let mut one_off = support::new_item(household.tasks_list_id, "Разовая для reopen");
    one_off.due_at = Some(now + Duration::hours(3));
    one_off.reminder_mode = Some(ItemReminderMode::Custom);
    one_off.reminder_offsets = Some(vec![30]);
    one_off.remind_at = Some(expected_remind_at);
    let one_off = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        one_off,
    )
    .await;
    let one_off_done = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        one_off.id,
        Some(one_off.version),
        "Europe/Moscow",
        action_now + Duration::minutes(4),
    )
    .await
    .expect("complete one-off");
    let one_off_reopened = items::reopen(
        &mut conn,
        household.household_id,
        &household.owner(),
        one_off_done.id,
        Some(one_off_done.version),
        action_now + Duration::minutes(5),
    )
    .await
    .expect("reopen one-off");
    assert_eq!(one_off_reopened.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(one_off_reopened.reminder_offsets, Some(vec![30]));
    assert_eq!(one_off_reopened.remind_at, Some(expected_remind_at));

    // 3. Повторяющееся событие: domain_ticker (apply_event_advance) сохраняет custom и сбрасывает remind_at.
    let mut rec_ev = support::new_item(household.events_list_id, "Ежедневный созвон");
    rec_ev.due_at = Some(now - Duration::hours(2));
    rec_ev.end_at = Some(now - Duration::hours(1));
    rec_ev.recurrence = Some(support::recurrence(RecurrenceFreq::Daily, vec![]));
    rec_ev.reminder_mode = Some(ItemReminderMode::Custom);
    rec_ev.reminder_offsets = Some(vec![30]);
    rec_ev.remind_at = Some(now - Duration::hours(3));
    let rec_ev = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        rec_ev,
    )
    .await;
    drop(conn);

    domain_ticker(&db.pool)
        .tick(now)
        .await
        .expect("advance event");

    let mut conn = db.pool.acquire().await.expect("conn");
    let advanced = items::get(&mut conn, household.household_id, rec_ev.id)
        .await
        .expect("advanced event");
    assert_eq!(advanced.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(advanced.reminder_offsets, Some(vec![30]));
    assert_eq!(advanced.remind_at, None);
    assert!(advanced.due_at.expect("due") > now);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn card_editor_remind_at_text_clear_switch_list_and_draft_item_hidden() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let msk = chrono_tz::Europe::Moscow;
    let today = local_today(&bot, msk);
    let tomorrow = today + Duration::days(1);

    // Пользовательское all_day_time = 07:45.
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        users::update_profile(
            &mut conn,
            household.household_id,
            &household.owner(),
            ProfileUpdate {
                notifications: Some(NotificationSettingsUpdate {
                    all_day_time: Some("07:45".into()),
                    ..NotificationSettingsUpdate::default()
                }),
                ..ProfileUpdate::default()
            },
            bot.now,
        )
        .await
        .expect("all_day_time");
    }

    // 1. Редактор задачи: ввод "завтра" → exact tomorrow + 07:45; затем ✖ Убрать время.
    bot.press("Задачи").await;
    bot.press("Добавить").await;
    bot.text("Редактор напоминания").await;
    bot.press("🔔 Напоминания").await;
    bot.press("⏰ Точное время").await;
    bot.text("завтра").await;
    bot.assert_screen_contains("07:45");
    bot.press("Применить").await;
    bot.press("Сохранить").await;

    let created = {
        let mut conn = db.pool.acquire().await.expect("conn");
        items::list_by_list(&mut conn, household.household_id, household.tasks_list_id)
            .await
            .expect("list")
            .into_iter()
            .find(|i| i.title == "Редактор напоминания")
            .expect("created task")
    };
    let remind_local = created.remind_at.expect("remind_at").with_timezone(&msk);
    assert_eq!(remind_local.date_naive(), tomorrow);
    assert_eq!((remind_local.hour(), remind_local.minute()), (7, 45));

    // Карточка задачи показывает строку 🔔 Напоминания для Default + remind_at.
    bot.press("Редактор напоминания").await;
    bot.assert_screen_contains("🔔 Напоминания: разовое:");

    // Кнопка ✖ Убрать время снимает remind_at.
    bot.press("Править").await;
    bot.press("🔔 Напоминания").await;
    bot.press("✖ Убрать время").await;
    bot.press("Применить").await;
    bot.press("Сохранить").await;

    let cleared = {
        let mut conn = db.pool.acquire().await.expect("conn");
        items::get(&mut conn, household.household_id, created.id)
            .await
            .expect("cleared")
    };
    assert_eq!(cleared.remind_at, None);

    // 2. Карточка события + правка напоминаний события.
    let ev = create_event(
        &db.pool,
        &household,
        "Встреча команды",
        local_utc(msk, tomorrow, 14, 0),
        local_utc(msk, tomorrow, 15, 0),
    )
    .await;
    bot.text("/start").await;
    bot.press("Повестка").await;
    bot.press("Встреча команды").await;
    bot.press("Править").await;
    bot.press("🔔 Напоминания").await;
    bot.press("Свои пороги").await;
    bot.press("1 ч").await;
    bot.press("Применить").await;
    bot.press("Сохранить").await;
    bot.assert_screen_contains("🔔 Напоминания: за 1 ч");

    let ev_after = {
        let mut conn = db.pool.acquire().await.expect("conn");
        items::get(&mut conn, household.household_id, ev.id)
            .await
            .expect("ev_after")
    };
    assert_eq!(ev_after.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(ev_after.reminder_offsets, Some(vec![60]));

    // 3. switch_list (Tasks → Shopping) сбрасывает все 3 поля напоминаний.
    bot.text("/start").await;
    bot.press("Задачи").await;
    bot.press("Добавить").await;
    bot.text("Перенести в покупки").await;
    bot.press("🔔 Напоминания").await;
    bot.press("Свои пороги").await;
    bot.press("15 мин").await;
    bot.press("⏰ Точное время").await;
    bot.text("завтра 12:00").await;
    bot.press("Применить").await;
    bot.press("Список").await;
    bot.press("Покупки").await;
    assert!(
        bot.find_button("🔔 Напоминания").is_none(),
        "reminder step must disappear after switching to Shopping"
    );
    bot.press("Сохранить").await;

    let switched = {
        let mut conn = db.pool.acquire().await.expect("conn");
        items::list_by_list(
            &mut conn,
            household.household_id,
            household.shopping_list_id,
        )
        .await
        .expect("shopping list")
        .into_iter()
        .find(|i| i.title == "Перенести в покупки")
        .expect("switched item")
    };
    assert_eq!(switched.reminder_mode, ItemReminderMode::Default);
    assert_eq!(switched.reminder_offsets, None);
    assert_eq!(switched.remind_at, None);

    // 4. Скрытие шага напоминаний в EditorTarget::DraftItem.
    let draft_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO capture_drafts (
             id, household_id, user_id, chat_id, source, mode, raw_text, parsed,
             status, expires_at
         ) VALUES ($1, $2, $3, $4, 'telegram', 'draft', 'Черновик задачи', $5, 'pending', $6)",
    )
    .bind(draft_id)
    .bind(household.household_id)
    .bind(household.owner_id)
    .bind(bot.chat)
    .bind(json!({
        "items": [{
            "target_kind": "tasks",
            "target_list": null,
            "title": "Черновик задачи",
            "notes": null,
            "due_date": null,
            "due_time": null,
            "priority": null,
            "assignee": null,
            "assignee_id": null,
            "tags": [],
            "quantity": null,
            "unit": null,
            "subtasks": [],
            "recurrence": null
        }],
        "clarifications": [],
        "clarifications_answered": 0
    }))
    .bind(bot.now + Duration::hours(24))
    .execute(&db.pool)
    .await
    .expect("capture draft");

    let edit_token = issue_notice_token(
        &db.pool,
        &bot,
        household.household_id,
        Action::DraftEdit { draft_id, index: 0 },
    )
    .await;
    let (msg_id, _) = bot.latest();
    bot.press_data(&edit_token, msg_id).await;
    assert!(
        bot.find_button("🔔 Напоминания").is_none(),
        "Step::Reminder must be hidden in DraftItem editor: {}",
        bot.screen()
    );
}

// ===========================================================================
// Группа 6. Snooze, REST API, `retention`, `admin::export` и регрессии
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snooze_four_buttons_custom_all_day_time_version_and_batch_snooze_mute_stale() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let msk = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, msk);
    let morning = local_utc(msk, day, 10, 0);
    bot.advance(morning - bot.now);

    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "reminders_enabled": true,
            "digest_enabled": false,
            "quiet_hours_enabled": false,
            "all_day_time": "07:30",
            "task_reminder_offsets": [15],
            "lead_minutes": 15
        }),
    )
    .await;

    let due = morning + Duration::minutes(10);
    let task = create_task(&db.pool, &household, "Тест 4 кнопок snooze", due, None).await;
    tick_and_deliver(&mut bot, &db.pool, morning).await;

    let (msg_id, html) = bot.latest();
    let labels: Vec<String> = buttons(&html).into_iter().map(|(l, _)| l).collect();
    for expected in ["15 мин", "1 ч", "3 ч", "Завтра в 07:30"] {
        assert!(
            labels.iter().any(|l| l.contains(expected)),
            "missing snooze button `{expected}` in {labels:?}"
        );
    }

    // Нажимаем «Завтра в 07:30» → создаётся snooze на завтра 07:30 MSK.
    let tomorrow_btn = buttons(&html)
        .into_iter()
        .find(|(l, _)| l.contains("Завтра в 07:30"))
        .expect("tomorrow button")
        .1;
    bot.press_data(&tomorrow_btn, msg_id).await;
    let snooze_at: DateTime<Utc> = sqlx::query_scalar(
        "SELECT scheduled_at FROM notification_deliveries
         WHERE item_id = $1 AND kind = 'snooze' AND status = 'pending'",
    )
    .bind(task.id)
    .fetch_one(&db.pool)
    .await
    .expect("snooze scheduled_at");
    assert_eq!(snooze_at, local_utc(msk, day + Duration::days(1), 7, 30));

    // Одиночный batch_snooze на Mute-задаче с устаревшей версией → тост про отключённые напоминания.
    let quiet_morning = local_utc(msk, day + Duration::days(2), 8, 0);
    let b_due = local_utc(msk, day + Duration::days(2), 9, 0);
    let t1 = create_task(&db.pool, &household, "Пакетная 1", b_due, None).await;
    let t2 = create_task(&db.pool, &household, "Пакетная 2", b_due, None).await;
    deferred_reminder(&db.pool, &household, t1.id, b_due, quiet_morning).await;
    deferred_reminder(&db.pool, &household, t2.id, b_due, quiet_morning).await;

    tick_and_deliver(&mut bot, &db.pool, quiet_morning).await;
    let (batch_msg_id, _) = bot.latest();
    let batch_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM notification_batches WHERE chat_id = $1
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("batch_id");

    // Переводим t1 в Mute (при этом версия t1 увеличивается!).
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        items::update(
            &mut conn,
            household.household_id,
            &household.owner(),
            t1.id,
            t1.version,
            ItemPatch {
                reminder_mode: Field::Value(ItemReminderMode::Mute),
                ..ItemPatch::default()
            },
            "Europe/Moscow",
            quiet_morning + Duration::minutes(1),
        )
        .await
        .expect("mute t1");
    }

    // Кликаем batch_snooze со СТАРОЙ версией t1.version.
    let stale_batch_snooze = issue_notice_token(
        &db.pool,
        &bot,
        household.household_id,
        Action::BatchSnooze {
            batch_id,
            item_id: t1.id,
            version: Some(t1.version),
        },
    )
    .await;
    bot.press_data(&stale_batch_snooze, batch_msg_id).await;

    let last_toast = bot
        .fake
        .answers()
        .last()
        .and_then(|(_, text, _)| text.clone())
        .unwrap_or_default();
    assert!(
        last_toast.contains("отключены"),
        "batch_snooze on muted task with stale version must toast about disabled reminders, got: {last_toast:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn member_notifications_rest_api_and_rollback_0033_0032_0033_roundtrip() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let other_household = support::create_household(&db.pool).await;
    let read_token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let write_token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    // 1. 403 до 422 (нет ha:write даже при невалидном UUID/теле).
    let (status, _) = support::request(
        &app,
        Method::PATCH,
        "/api/v1/members/not-a-uuid/notifications",
        Some(&read_token),
        Some(json!({ "task_reminder_offsets": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 2. 404 для чужого и удалённого участника до 422.
    let (status, _) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", other_household.owner_id),
        Some(&write_token),
        Some(json!({ "task_reminder_offsets": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    sqlx::query("UPDATE users SET deleted_at = NOW() WHERE id = $1")
        .bind(household.member_id)
        .execute(&db.pool)
        .await
        .expect("soft delete member");
    let (status, _) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.member_id),
        Some(&write_token),
        Some(json!({ "task_reminder_offsets": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 3. Строгий 422 на enum-опечатку, пустой task_reminder_offsets и конфликт lead_minutes.
    for bad_body in [
        json!({ "reminder_min_priority": "critical" }),
        json!({ "digest_scope": "family" }),
        json!({ "task_reminder_offsets": [] }),
        json!({ "lead_minutes": 30, "task_reminder_offsets": [60, 15] }),
    ] {
        let (status, body) = support::request(
            &app,
            Method::PATCH,
            &format!("/api/v1/members/{}/notifications", household.owner_id),
            Some(&write_token),
            Some(bad_body.clone()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "expected 422 for {bad_body}: {body}"
        );
    }

    // 4. event_reminder_offsets: [] и null — валидный сброс к наследованию.
    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&write_token),
        Some(json!({
            "task_reminder_offsets": [1440, 60],
            "event_reminder_offsets": [30]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["event_reminder_offsets"], json!([30]));

    for reset in [
        json!({ "event_reminder_offsets": [] }),
        json!({ "event_reminder_offsets": null }),
    ] {
        let (status, body) = support::request(
            &app,
            Method::PATCH,
            &format!("/api/v1/members/{}/notifications", household.owner_id),
            Some(&write_token),
            Some(reset),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["event_reminder_offsets"], json!([]));
    }

    // 5. 0033→0032→0033 rollback round-trip с расходящимся lead_minutes (60 vs [10080, 1440]).
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "lead_minutes": 60,
            "task_reminder_offsets": [10080, 1440],
            "digest_time": "07:45",
            "evening_digest_enabled": true
        }),
    )
    .await;

    let (status, get_body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&read_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{get_body}");
    assert_eq!(get_body["task_reminder_offsets"], json!([10080, 1440]));
    assert_eq!(get_body["digest_time"], "07:45");
    assert_eq!(get_body["evening_digest_enabled"], true);

    let (status, patch_body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&write_token),
        Some(json!({ "digest_skip_empty": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patch_body}");
    assert_eq!(patch_body["digest_skip_empty"], true);
    assert_eq!(patch_body["task_reminder_offsets"], json!([10080, 1440]));
    assert_eq!(patch_body["lead_minutes"], 1440);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_nine_days_and_open_task_vs_past_event_protection() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let chat = user_chat_id(&db.pool, household.owner_id).await;
    let now = Utc::now();

    let open_task = create_task(
        &db.pool,
        &household,
        "Открытая задача",
        now - Duration::days(20),
        None,
    )
    .await;
    let past_ev = create_event(
        &db.pool,
        &household,
        "Старое событие",
        now - Duration::days(15),
        now - Duration::days(15) + Duration::hours(1),
    )
    .await;

    // 1. Обычное reminder возрастом 5 дней (при outbox_days = 2) сохраняется (минимум 9 дней).
    let young_rem = insert_sent_outbox_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        chat,
        open_task.id,
        "reminder",
        &timed_offset_occurrence_key(now - Duration::days(4), 10080),
        None,
        now - Duration::days(5),
        now - Duration::days(5),
    )
    .await;

    // 2. Обычное reminder возрастом 10 дней удаляется.
    let old_rem = insert_sent_outbox_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        chat,
        open_task.id,
        "reminder",
        &timed_offset_occurrence_key(now - Duration::days(11), 60),
        None,
        now - Duration::days(10),
        now - Duration::days(10),
    )
    .await;

    // 3. at: и #overdue: на открытой задаче защищены даже в возрасте 12 дней.
    let old_at_task = insert_sent_outbox_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        chat,
        open_task.id,
        "reminder",
        &remind_at_occurrence_key(now - Duration::days(12)),
        None,
        now - Duration::days(12),
        now - Duration::days(12),
    )
    .await;
    let old_overdue_task = insert_sent_outbox_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        chat,
        open_task.id,
        "reminder",
        &overdue_timed_occurrence_key(now - Duration::days(20), 1),
        None,
        now - Duration::days(12),
        now - Duration::days(12),
    )
    .await;

    // 4. at: на прошедшем событии в возрасте 12 дней очищается.
    let old_at_past_ev = insert_sent_outbox_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        chat,
        past_ev.id,
        "reminder",
        &remind_at_occurrence_key(now - Duration::days(12)),
        None,
        now - Duration::days(12),
        now - Duration::days(12),
    )
    .await;

    let cfg = RetentionConfig {
        updates_days: 30,
        drafts_days: 7,
        llm_runs_days: 30,
        events_days: 90,
        deleted_days: 30,
        outbox_days: 2,
        audit_days: 180,
    };
    retention::run(&db.pool, &cfg, now)
        .await
        .expect("retention::run");

    let exists = |id: Uuid| {
        let pool = db.pool.clone();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM notification_deliveries WHERE id = $1)",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("exists")
        }
    };

    assert!(
        exists(young_rem).await,
        "5-day reminder must survive 9-day retention"
    );
    assert!(
        !exists(old_rem).await,
        "10-day regular reminder must be purged"
    );
    assert!(
        exists(old_at_task).await,
        "at: on open task must be protected"
    );
    assert!(
        exists(old_overdue_task).await,
        "#overdue: on open task must be protected"
    );
    assert!(
        !exists(old_at_past_ev).await,
        "at: on past event must be purged"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_export_handles_digest_deliveries_and_reminder_fields() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = support::utc(2026, 11, 29, 10, 0);

    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "task_reminder_offsets": [1440, 60],
            "urgent_bypass_quiet_hours": true,
            "evening_digest_enabled": true
        }),
    )
    .await;

    let mut t = support::new_item(household.tasks_list_id, "Экспорт с напоминанием");
    t.due_at = Some(now + Duration::hours(5));
    t.reminder_mode = Some(ItemReminderMode::Custom);
    t.reminder_offsets = Some(vec![120, 15]);
    t.remind_at = Some(now + Duration::hours(1));
    let t = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        t,
    )
    .await;

    // Вставляем сводку с item_id IS NULL (ранее ломало admin::export -> reminders_for).
    insert_digest_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        &digest_occurrence_key(support::date(2026, 11, 29)),
        now,
        false,
    )
    .await;

    let exported = admin::export(
        &db.pool,
        TenancyMode::Multi,
        Some(household.household_id),
        now,
    )
    .await
    .expect("admin::export must succeed with digest rows (item_id IS NULL)");

    let exported_json: Value = serde_json::to_value(&exported).expect("serialize export");
    let exported_item = exported_json["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|i| i["id"] == json!(t.id))
        .expect("exported item");
    assert_eq!(exported_item["reminder_mode"], "custom");
    assert_eq!(exported_item["reminder_offsets"], json!([120, 15]));
    assert_eq!(exported_item["remind_at"], json!(now + Duration::hours(1)));

    let owner = exported_json["members"]
        .as_array()
        .expect("members array")
        .iter()
        .find(|m| m["id"] == json!(household.owner_id))
        .expect("owner member");
    assert_eq!(
        owner["settings"]["notifications"]["task_reminder_offsets"],
        json!([1440, 60])
    );
    assert_eq!(
        owner["settings"]["notifications"]["urgent_bypass_quiet_hours"],
        true
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_rmw_reminder_offsets_in_toggle_and_form_lead_preserves_parallel_db_update() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);
    let lock_key = i64::from_be_bytes(
        household.owner_id.as_bytes()[8..]
            .try_into()
            .expect("uuid has 16 bytes"),
    );

    // 1. Бот открывает Screen::ReminderOffsets { target: Tasks } при [15].
    open_notifications(&mut bot).await;
    bot.press("Настроить напоминания").await;
    bot.press("⏱ Смещения задач").await;
    bot.assert_screen_contains("Смещения задач");

    // Перекрытие транзакций под delivery::recipient_lock:
    // параллельная транзакция держит advisory-блокировку получателя, записывает [60, 15] и коммитит
    // через 80 мс; в это время бот вызывает toggle_reminder_offset («1 д»), обязан дождаться снятия
    // recipient_lock, прочитать свежую строку [60, 15] и сохранить [1440, 60, 15] без потери 60.
    let mut tx = db.pool.begin().await.expect("begin tx1");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(lock_key)
        .execute(&mut *tx)
        .await
        .expect("acquire recipient_lock");

    let owner_id = household.owner_id;
    let locker = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        sqlx::query(
            "UPDATE users
             SET settings = jsonb_set(
                 settings, '{notifications}',
                 COALESCE(settings->'notifications', '{}'::jsonb)
                     || jsonb_build_object('task_reminder_offsets', jsonb_build_array(60, 15), 'lead_minutes', 15),
                 true
             )
             WHERE id = $1",
        )
        .bind(owner_id)
        .execute(&mut *tx)
        .await
        .expect("update under lock");
        tx.commit().await.expect("commit tx1");
    });

    bot.press("1 д").await;
    locker.await.expect("locker task");

    let after_toggle: Value = sqlx::query_scalar("SELECT settings FROM users WHERE id = $1")
        .bind(household.owner_id)
        .fetch_one(&db.pool)
        .await
        .expect("settings after toggle");
    assert_eq!(
        NotificationSettings::from_settings(&after_toggle).effective_task_offsets(),
        vec![1440, 60, 15],
        "toggle_reminder_offset must serialize on recipient_lock and preserve concurrent DB update"
    );

    // 2. Аналогично для Form::Lead: сбрасываем к [15], открываем «Своё…»,
    // параллельная транзакция под recipient_lock ставит [60, 15] и коммитит, пока бот отправляет "120"
    // → итог [120, 60, 15].
    let (status, _) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&token),
        Some(json!({ "task_reminder_offsets": [15] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    bot.press("Своё…").await;

    let mut tx2 = db.pool.begin().await.expect("begin tx2");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(lock_key)
        .execute(&mut *tx2)
        .await
        .expect("acquire recipient_lock 2");

    let locker2 = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        sqlx::query(
            "UPDATE users
             SET settings = jsonb_set(
                 settings, '{notifications}',
                 COALESCE(settings->'notifications', '{}'::jsonb)
                     || jsonb_build_object('task_reminder_offsets', jsonb_build_array(60, 15), 'lead_minutes', 15),
                 true
             )
             WHERE id = $1",
        )
        .bind(owner_id)
        .execute(&mut *tx2)
        .await
        .expect("update under lock 2");
        tx2.commit().await.expect("commit tx2");
    });

    bot.text("120").await;
    locker2.await.expect("locker2 task");

    let after_lead: Value = sqlx::query_scalar("SELECT settings FROM users WHERE id = $1")
        .bind(household.owner_id)
        .fetch_one(&db.pool)
        .await
        .expect("settings after lead");
    assert_eq!(
        NotificationSettings::from_settings(&after_lead).effective_task_offsets(),
        vec![120, 60, 15],
        "Form::Lead must serialize on recipient_lock and preserve concurrent DB update"
    );
}
