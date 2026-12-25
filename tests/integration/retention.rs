//! Интеграционные тесты retention и purge.

use crate::support;

// Каждый тест работает в своей базе: `retention::run` чистит всю базу целиком,
// и в общей базе параллельный тест успевал удалить строки соседа раньше, чем
// тот читал статистику.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;
use tasklerq::app::build_application;
use tasklerq::config::{Config, RetentionConfig};
use tasklerq::domain::models::ListKind;
use tasklerq::jobs::retention::{self, RetentionStats, RetentionWorker};
use tasklerq::storage::repositories::{items, lists};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

fn config() -> RetentionConfig {
    RetentionConfig {
        updates_days: 30,
        drafts_days: 7,
        llm_runs_days: 30,
        events_days: 90,
        deleted_days: 30,
        outbox_days: 30,
        audit_days: 180,
    }
}

async fn insert_admin_code(
    pool: &PgPool,
    code_hash: &str,
    purpose: &str,
    created_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    used_at: Option<DateTime<Utc>>,
) {
    sqlx::query(
        "INSERT INTO admin_one_time_codes (
             id, purpose, code_hash, created_at, expires_at, used_at
         )
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(Uuid::now_v7())
    .bind(purpose)
    .bind(code_hash)
    .bind(created_at)
    .bind(expires_at)
    .bind(used_at)
    .execute(pool)
    .await
    .expect("admin one-time code");
}

async fn insert_admin_session(
    pool: &PgPool,
    token_hash: &str,
    created_at: DateTime<Utc>,
    last_seen_at: DateTime<Utc>,
) {
    sqlx::query(
        "INSERT INTO admin_sessions (id, token_hash, created_at, last_seen_at)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(Uuid::now_v7())
    .bind(token_hash)
    .bind(created_at)
    .bind(last_seen_at)
    .execute(pool)
    .await
    .expect("admin session");
}

#[allow(clippy::too_many_arguments)]
async fn insert_delivery(
    pool: &PgPool,
    household_id: Uuid,
    user_id: Uuid,
    occurrence_key: &str,
    status: &str,
    updated_at: DateTime<Utc>,
    deferred: bool,
    outbox_seq: Option<i64>,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind, status,
             scheduled_at, deferred, outbox_seq, created_at, updated_at
         )
         VALUES ($1, $2, $3, NULL, $4, 'digest', $5::notification_status,
                 $6, $7, $8, $6, $6)",
    )
    .bind(id)
    .bind(household_id)
    .bind(user_id)
    .bind(occurrence_key)
    .bind(status)
    .bind(updated_at)
    .bind(deferred)
    .bind(outbox_seq)
    .execute(pool)
    .await
    .expect("notification delivery");
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_expires_drafts_and_purges_old_data() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let doomed = support::create_household(&db.pool).await;
    let now = Utc::now();
    let old = now - Duration::days(31);

    let active = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Активная"),
    )
    .await;

    let old_deleted = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Давно удалённая"),
    )
    .await;
    let recent_deleted = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Недавно удалённая"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let old_list = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Checklist,
        "Старый список",
        now,
    )
    .await
    .expect("list");
    let list_item = support::create_item(
        &db.pool,
        &household,
        old_list.id,
        &household.owner(),
        support::new_item(old_list.id, "Элемент старого списка"),
    )
    .await;

    items::soft_delete(
        &mut conn,
        household.household_id,
        &household.owner(),
        old_deleted.id,
        old,
    )
    .await
    .expect("old delete");
    items::soft_delete(
        &mut conn,
        household.household_id,
        &household.owner(),
        recent_deleted.id,
        now - Duration::days(5),
    )
    .await
    .expect("recent delete");
    lists::delete(&mut conn, household.household_id, old_list.id, true, old)
        .await
        .expect("delete old list");

    sqlx::query("UPDATE households SET deleted_at = $2 WHERE id = $1")
        .bind(doomed.household_id)
        .bind(old)
        .execute(&mut *conn)
        .await
        .expect("delete doomed household");

    sqlx::query(
        "UPDATE item_events SET created_at = $2
         WHERE item_id = $1 AND event_type = 'created'",
    )
    .bind(active.id)
    .bind(now - Duration::days(100))
    .execute(&mut *conn)
    .await
    .expect("backdate event");

    let expired_recent = Uuid::now_v7();
    let expired_old = Uuid::now_v7();
    let pending = Uuid::now_v7();
    for (id, created_at, expires_at) in [
        (
            expired_recent,
            now - Duration::days(1),
            now - Duration::hours(1),
        ),
        (
            expired_old,
            now - Duration::days(10),
            now - Duration::days(9),
        ),
        (pending, now - Duration::days(1), now + Duration::days(1)),
    ] {
        sqlx::query(
            "INSERT INTO capture_drafts (
                 id, household_id, source, mode, raw_text, status, created_at, expires_at
             )
             VALUES ($1, $2, 'api', 'auto', 'черновик', 'pending', $3, $4)",
        )
        .bind(id)
        .bind(household.household_id)
        .bind(created_at)
        .bind(expires_at)
        .execute(&mut *conn)
        .await
        .expect("draft");
    }

    let stats = retention::run(&db.pool, &config(), now)
        .await
        .expect("retention run");

    assert_eq!(stats.expired_drafts, 2);
    assert_eq!(stats.purged_items, 2);
    assert_eq!(stats.purged_lists, 1);
    assert_eq!(stats.purged_households, 1);
    assert_eq!(stats.purged_events, 1);
    assert_eq!(stats.purged_drafts, 1);

    let remaining_items: i64 = sqlx::query_scalar("SELECT count(*) FROM items WHERE id = ANY($1)")
        .bind(vec![
            active.id,
            old_deleted.id,
            recent_deleted.id,
            list_item.id,
        ])
        .fetch_one(&mut *conn)
        .await
        .expect("count items");
    assert_eq!(
        remaining_items, 2,
        "only active and recently deleted remain"
    );

    let recent_deleted_at: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT deleted_at FROM items WHERE id = $1")
            .bind(recent_deleted.id)
            .fetch_one(&mut *conn)
            .await
            .expect("recent deleted item");
    assert!(recent_deleted_at.is_some());

    let list_exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM lists WHERE id = $1)")
        .bind(old_list.id)
        .fetch_one(&mut *conn)
        .await
        .expect("list exists");
    assert!(!list_exists);

    let household_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM households WHERE id = $1)")
            .bind(doomed.household_id)
            .fetch_one(&mut *conn)
            .await
            .expect("household exists");
    assert!(!household_exists);

    let active_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM item_events WHERE item_id = $1")
            .bind(active.id)
            .fetch_one(&mut *conn)
            .await
            .expect("events");
    assert_eq!(active_events, 0);

    let statuses: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id, status::text FROM capture_drafts WHERE id = ANY($1)")
            .bind(vec![expired_recent, expired_old, pending])
            .fetch_all(&mut *conn)
            .await
            .expect("draft statuses");
    assert_eq!(statuses.len(), 2, "old draft is purged");
    assert!(
        statuses
            .iter()
            .any(|(id, status)| *id == expired_recent && status == "expired")
    );
    assert!(
        statuses
            .iter()
            .any(|(id, status)| *id == pending && status == "pending")
    );

    let repeated = retention::run(&db.pool, &config(), now)
        .await
        .expect("second run");
    assert_eq!(repeated.expired_drafts, 0);
    assert_eq!(repeated.purged_items, 0);
    assert_eq!(repeated.purged_lists, 0);
    assert_eq!(repeated.purged_households, 0);
    assert_eq!(repeated.purged_events, 0);
    assert_eq!(repeated.purged_drafts, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_purges_old_audit_events_only() {
    use tasklerq::domain::identity::AuditEventType;
    use tasklerq::domain::models::{Actor, ActorType};
    use tasklerq::storage::repositories::audit;

    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");
    let actor = Actor::system(ActorType::System);

    for (age_days, label) in [(200, "old"), (10, "recent")] {
        audit::record(
            &mut conn,
            Some(household.household_id),
            &actor,
            AuditEventType::MemberLeft,
            serde_json::json!({"label": label}),
            now - Duration::days(age_days),
        )
        .await
        .expect("event");
    }

    let stats = retention::run(&db.pool, &config(), now)
        .await
        .expect("retention");
    assert!(stats.purged_audit_events >= 1);

    let labels: Vec<String> = sqlx::query_scalar(
        "SELECT payload->>'label' FROM audit_events
         WHERE household_id = $1 AND payload ? 'label'",
    )
    .bind(household.household_id)
    .fetch_all(&db.pool)
    .await
    .expect("labels");
    assert_eq!(labels, vec!["recent".to_owned()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_purges_finished_invites_only() {
    use tasklerq::storage::repositories::invites;

    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let long_ago = now - Duration::days(400);

    // Истёкшее давно, использованное давно, отозванное давно и свежее активное.
    let mut conn = db.pool.acquire().await.expect("connection");
    let mut created = Vec::new();
    for (age, name) in [
        (long_ago, "expired"),
        (long_ago, "used"),
        (long_ago, "revoked"),
    ] {
        let invite = invites::create(&mut conn, household.household_id, &household.owner(), age)
            .await
            .expect(name);
        created.push(invite.invite.id);
    }
    sqlx::query("UPDATE invites SET used_by_user_id = $2, used_at = $3 WHERE id = $1")
        .bind(created[1])
        .bind(household.member_id)
        .bind(long_ago)
        .execute(&mut *conn)
        .await
        .expect("mark used");
    sqlx::query("UPDATE invites SET revoked_at = $2 WHERE id = $1")
        .bind(created[2])
        .bind(long_ago)
        .execute(&mut *conn)
        .await
        .expect("mark revoked");
    let fresh = invites::create(&mut conn, household.household_id, &household.owner(), now)
        .await
        .expect("fresh");
    drop(conn);

    // Тесты файла идут параллельно на одной базе, и чужой запуск retention мог
    // удалить строки раньше, поэтому счётчик не проверяется, только состояние.
    retention::run(&db.pool, &config(), now)
        .await
        .expect("retention");

    let left: Vec<uuid::Uuid> =
        sqlx::query_scalar("SELECT id FROM invites WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_all(&db.pool)
            .await
            .expect("invites");
    assert_eq!(left, vec![fresh.invite.id]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_purges_llm_runs_older_than_the_retention_window() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let old = Uuid::now_v7();
    let recent = Uuid::now_v7();

    for (id, created) in [
        (old, now - Duration::days(31)),
        (recent, now - Duration::days(5)),
    ] {
        sqlx::query(
            "INSERT INTO llm_runs (
                 id, household_id, source, mode, prompt_version, status,
                 latency_ms, created_at
             )
             VALUES ($1, $2, 'telegram', 'draft', 'capture-v2', 'success', 1200, $3)",
        )
        .bind(id)
        .bind(household.household_id)
        .bind(created)
        .execute(&db.pool)
        .await
        .expect("llm run");
    }

    let stats = retention::run(&db.pool, &config(), now)
        .await
        .expect("retention");
    assert!(stats.purged_llm_runs >= 1);

    let left: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM llm_runs WHERE id = ANY($1)")
        .bind(vec![old, recent])
        .fetch_all(&db.pool)
        .await
        .expect("runs");
    assert_eq!(left, vec![recent]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_purges_finished_telegram_data_but_keeps_pending() {
    let db = support::isolated_db().await;
    let now = Utc::now();
    let old = now - Duration::days(40);
    let tag = Uuid::now_v7().to_string();

    // Обновления: старые обработанные и мёртвые удаляются, ожидающие остаются.
    for (id, status, received) in [
        (7_100_001_i64, "processed", old),
        (7_100_002, "dead", old),
        (7_100_003, "pending", old),
        (7_100_004, "processed", now),
    ] {
        sqlx::query(
            "INSERT INTO telegram_updates (update_id, payload, status, received_at)
             VALUES ($1, '{}'::jsonb, $2::update_status, $3)",
        )
        .bind(id)
        .bind(status)
        .bind(received)
        .execute(&db.pool)
        .await
        .expect("update");
    }
    // Outbox: старые отправленные, пропущенные и мёртвые удаляются, ожидающие остаются.
    for (status, created) in [
        ("sent", old),
        ("skipped", old),
        ("dead", old),
        ("pending", old),
        ("sent", now),
    ] {
        sqlx::query(
            "INSERT INTO outbox (chat_id, kind, payload, status, created_at, dedupe_key)
             VALUES (1, 'message', '{}'::jsonb, $1::outbox_status, $2, $3)",
        )
        .bind(status)
        .bind(created)
        .bind(format!("{tag}:{status}:{}", created.timestamp()))
        .execute(&db.pool)
        .await
        .expect("outbox");
    }
    sqlx::query(
        "INSERT INTO conversation_states (chat_id, telegram_user_id, kind, expires_at)
         VALUES (7100001, 1, 'search', $1), (7100002, 1, 'search', $2)",
    )
    .bind(now - Duration::minutes(1))
    .bind(now + Duration::minutes(10))
    .execute(&db.pool)
    .await
    .expect("forms");

    let stats = retention::run(&db.pool, &config(), now)
        .await
        .expect("retention");

    assert!(stats.purged_updates >= 1);
    assert!(stats.purged_outbox >= 1);
    assert!(stats.purged_conversations >= 1);
    let remaining: Vec<(i64,)> = sqlx::query_as(
        "SELECT update_id FROM telegram_updates WHERE update_id BETWEEN 7100001 AND 7100004 ORDER BY 1",
    )
    .fetch_all(&db.pool)
    .await
    .expect("remaining");
    assert_eq!(remaining, [(7_100_003,), (7_100_004,)]);
    let outbox: Vec<(String,)> = sqlx::query_as(
        "SELECT status::text FROM outbox WHERE dedupe_key LIKE $1 ORDER BY status::text",
    )
    .bind(format!("{tag}%"))
    .fetch_all(&db.pool)
    .await
    .expect("outbox");
    assert_eq!(outbox, [("pending".to_owned(),), ("sent".to_owned(),)]);
    let forms: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM conversation_states WHERE chat_id IN (7100001, 7100002)",
    )
    .fetch_one(&db.pool)
    .await
    .expect("forms");
    assert_eq!(forms, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_purges_capture_request_reservations_with_the_drafts() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let old = now - Duration::days(8);
    let recent = now - Duration::days(1);

    for (key, created_at) in [("old", old), ("recent", recent)] {
        sqlx::query(
            "INSERT INTO capture_requests (
                 household_id, source, idempotency_key, request_hash, capture_id,
                 response, created_at, completed_at
             )
             VALUES ($1, 'api', $2, 'hash', $3, NULL, $4, NULL)",
        )
        .bind(household.household_id)
        .bind(key)
        .bind(Uuid::now_v7())
        .bind(created_at)
        .execute(&db.pool)
        .await
        .expect("capture request");
    }

    let stats = retention::run(&db.pool, &config(), now)
        .await
        .expect("retention");

    assert_eq!(stats.purged_capture_requests, 1);
    let remaining: Vec<(String,)> =
        sqlx::query_as("SELECT idempotency_key FROM capture_requests WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_all(&db.pool)
            .await
            .expect("remaining reservations");
    assert_eq!(remaining, [("recent".to_owned(),)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_purges_finished_notification_deliveries_but_keeps_pending() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let old = now - Duration::days(40);

    let old_sent = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        "old-sent",
        "sent",
        old,
        false,
        None,
    )
    .await;
    let old_cancelled = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        "old-cancelled",
        "cancelled",
        old,
        false,
        None,
    )
    .await;
    let recent_sent = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        "recent-sent",
        "sent",
        now - Duration::days(1),
        false,
        None,
    )
    .await;
    let old_pending = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        "old-pending",
        "pending",
        old,
        false,
        None,
    )
    .await;
    let old_deferred = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        "old-deferred",
        "pending",
        old,
        true,
        None,
    )
    .await;

    let stats = retention::run(&db.pool, &config(), now)
        .await
        .expect("retention");

    assert_eq!(stats.purged_notification_deliveries, 2);
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM notification_deliveries ORDER BY id")
        .fetch_all(&db.pool)
        .await
        .expect("deliveries");
    assert_eq!(left.len(), 3);
    assert!(!left.contains(&old_sent));
    assert!(!left.contains(&old_cancelled));
    assert!(left.contains(&recent_sent));
    assert!(left.contains(&old_pending), "pending must never be purged");
    assert!(
        left.contains(&old_deferred),
        "deferred pending must never be purged"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_purges_an_outbox_message_referenced_by_a_delivery() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let old = now - Duration::days(40);

    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload, status, created_at, dedupe_key)
         VALUES (1, 'message', '{}'::jsonb, 'sent', $1, $2)
         RETURNING seq",
    )
    .bind(old)
    .bind(format!("retention-fk:{}", Uuid::now_v7()))
    .fetch_one(&db.pool)
    .await
    .expect("outbox message");
    // Доставка моложе срока хранения, поэтому её удаляет не retention
    // доставок; ссылка обнуляется `ON DELETE SET NULL` при очистке outbox.
    let delivery = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        "referenced-outbox",
        "sent",
        now,
        false,
        Some(seq),
    )
    .await;

    let stats = retention::run(&db.pool, &config(), now)
        .await
        .expect("retention must not fail on the outbox foreign key");

    assert!(stats.purged_outbox >= 1);
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM outbox WHERE seq = $1)")
        .bind(seq)
        .fetch_one(&db.pool)
        .await
        .expect("outbox exists");
    assert!(!exists);
    let outbox_seq: Option<i64> =
        sqlx::query_scalar("SELECT outbox_seq FROM notification_deliveries WHERE id = $1")
            .bind(delivery)
            .fetch_one(&db.pool)
            .await
            .expect("delivery");
    assert_eq!(outbox_seq, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_keeps_outbox_rows_younger_than_48_hours_with_one_day_retention() {
    let db = support::isolated_db().await;
    let now = Utc::now();
    let tag = Uuid::now_v7().to_string();
    let config = RetentionConfig {
        outbox_days: 1,
        ..config()
    };

    // Окно замены прежней сводки — 47 часов (design 0017, решение 6):
    // строка outbox моложе 48 часов остаётся даже при сроке в одни сутки.
    let mut seqs = Vec::new();
    for age_hours in [30, 50] {
        let sent_at = now - Duration::hours(age_hours);
        let seq: i64 = sqlx::query_scalar(
            "INSERT INTO outbox (
                 chat_id, kind, payload, status, created_at, sent_at, message_id, dedupe_key
             )
             VALUES (1, 'message', '{}'::jsonb, 'sent', $1, $1, $2, $3)
             RETURNING seq",
        )
        .bind(sent_at)
        .bind(age_hours)
        .bind(format!("{tag}:{age_hours}"))
        .fetch_one(&db.pool)
        .await
        .expect("outbox message");
        seqs.push(seq);
    }

    retention::run(&db.pool, &config, now)
        .await
        .expect("retention");

    let recent_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM outbox WHERE seq = $1)")
            .bind(seqs[0])
            .fetch_one(&db.pool)
            .await
            .expect("recent outbox");
    assert!(
        recent_exists,
        "a sent outbox row 30 hours old must survive the 48-hour floor"
    );
    let old_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM outbox WHERE seq = $1)")
            .bind(seqs[1])
            .fetch_one(&db.pool)
            .await
            .expect("old outbox");
    assert!(!old_exists, "a sent outbox row 50 hours old must be purged");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_keeps_finished_deliveries_younger_than_48_hours_with_one_day_retention() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let config = RetentionConfig {
        outbox_days: 1,
        ..config()
    };

    // Нижняя граница 48 часов — у общей отсечки outbox, поэтому она действует
    // и на завершённые доставки: `sent` возрастом 30 часов остаётся,
    // 50 часов — удаляется.
    let recent = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        "recent-sent",
        "sent",
        now - Duration::hours(30),
        false,
        None,
    )
    .await;
    insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        "old-sent",
        "sent",
        now - Duration::hours(50),
        false,
        None,
    )
    .await;

    let stats = retention::run(&db.pool, &config, now)
        .await
        .expect("retention");
    assert_eq!(stats.purged_notification_deliveries, 1);

    let left: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM notification_deliveries ORDER BY id")
        .fetch_all(&db.pool)
        .await
        .expect("deliveries");
    assert_eq!(
        left,
        vec![recent],
        "only the 50-hour-old delivery is purged"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_keeps_delayed_sent_outbox_and_linked_delivery_until_48h_after_sent_at() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let tag = Uuid::now_v7().to_string();
    let config = RetentionConfig {
        outbox_days: 1,
        ..config()
    };

    // Задержанная отправка: поставлена 50 ч назад, но доставлена 30 ч назад.
    // При RETENTION_OUTBOX_DAYS=1 (пол 48 ч от sent_at) должны выжить и строка
    // outbox, и связанная sent-доставка с устаревшим updated_at.
    let recent_seq: i64 = sqlx::query_scalar(
        "INSERT INTO outbox (
             chat_id, kind, payload, status, created_at, sent_at, message_id, dedupe_key
         )
         VALUES (1, 'message', '{}'::jsonb, 'sent', $1, $2, 101, $3)
         RETURNING seq",
    )
    .bind(now - Duration::hours(50))
    .bind(now - Duration::hours(30))
    .bind(format!("{tag}:delayed-recent"))
    .fetch_one(&db.pool)
    .await
    .expect("delayed recent outbox");
    let recent_delivery = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        "delayed-recent",
        "sent",
        now - Duration::hours(50),
        false,
        Some(recent_seq),
    )
    .await;

    // Отправка старше 48 ч от sent_at: в одном проходе удаляются и outbox,
    // и связанная sent-доставка (после ON DELETE SET NULL).
    let old_seq: i64 = sqlx::query_scalar(
        "INSERT INTO outbox (
             chat_id, kind, payload, status, created_at, sent_at, message_id, dedupe_key
         )
         VALUES (1, 'message', '{}'::jsonb, 'sent', $1, $2, 102, $3)
         RETURNING seq",
    )
    .bind(now - Duration::hours(60))
    .bind(now - Duration::hours(50))
    .bind(format!("{tag}:delayed-old"))
    .fetch_one(&db.pool)
    .await
    .expect("delayed old outbox");
    let old_delivery = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        "delayed-old",
        "sent",
        now - Duration::hours(50),
        false,
        Some(old_seq),
    )
    .await;

    retention::run(&db.pool, &config, now)
        .await
        .expect("retention");

    let recent_outbox_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM outbox WHERE seq = $1)")
            .bind(recent_seq)
            .fetch_one(&db.pool)
            .await
            .expect("recent outbox exists");
    assert!(
        recent_outbox_exists,
        "delayed sent outbox row with sent_at 30h ago must survive"
    );
    let recent_delivery_outbox_seq: Option<Option<i64>> =
        sqlx::query_scalar("SELECT outbox_seq FROM notification_deliveries WHERE id = $1")
            .bind(recent_delivery)
            .fetch_optional(&db.pool)
            .await
            .expect("recent delivery");
    assert_eq!(
        recent_delivery_outbox_seq,
        Some(Some(recent_seq)),
        "linked sent delivery must survive while its outbox row is alive"
    );

    let old_outbox_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM outbox WHERE seq = $1)")
            .bind(old_seq)
            .fetch_one(&db.pool)
            .await
            .expect("old outbox exists");
    assert!(
        !old_outbox_exists,
        "sent outbox row with sent_at 50h ago must be purged"
    );
    let old_delivery_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM notification_deliveries WHERE id = $1)")
            .bind(old_delivery)
            .fetch_one(&db.pool)
            .await
            .expect("old delivery exists");
    assert!(
        !old_delivery_exists,
        "linked sent delivery must be purged in the same pass once its outbox row is deleted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_purges_dead_by_dead_at_and_skipped_by_created_at() {
    let db = support::isolated_db().await;
    let now = Utc::now();
    let tag = Uuid::now_v7().to_string();
    let config = RetentionConfig {
        outbox_days: 1,
        ..config()
    };

    let dead_recent: i64 = sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload, status, created_at, dead_at, dedupe_key)
         VALUES (1, 'message', '{}'::jsonb, 'dead', $1, $2, $3)
         RETURNING seq",
    )
    .bind(now - Duration::hours(50))
    .bind(now - Duration::hours(30))
    .bind(format!("{tag}:dead-recent"))
    .fetch_one(&db.pool)
    .await
    .expect("dead recent");

    let dead_old: i64 = sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload, status, created_at, dead_at, dedupe_key)
         VALUES (1, 'message', '{}'::jsonb, 'dead', $1, $2, $3)
         RETURNING seq",
    )
    .bind(now - Duration::hours(60))
    .bind(now - Duration::hours(50))
    .bind(format!("{tag}:dead-old"))
    .fetch_one(&db.pool)
    .await
    .expect("dead old");

    let skipped_recent: i64 = sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload, status, created_at, dedupe_key)
         VALUES (1, 'message', '{}'::jsonb, 'skipped', $1, $2)
         RETURNING seq",
    )
    .bind(now - Duration::hours(30))
    .bind(format!("{tag}:skipped-recent"))
    .fetch_one(&db.pool)
    .await
    .expect("skipped recent");

    let skipped_old: i64 = sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload, status, created_at, dedupe_key)
         VALUES (1, 'message', '{}'::jsonb, 'skipped', $1, $2)
         RETURNING seq",
    )
    .bind(now - Duration::hours(50))
    .bind(format!("{tag}:skipped-old"))
    .fetch_one(&db.pool)
    .await
    .expect("skipped old");

    retention::run(&db.pool, &config, now)
        .await
        .expect("retention");

    for (label, seq, expected) in [
        ("dead_recent", dead_recent, true),
        ("dead_old", dead_old, false),
        ("skipped_recent", skipped_recent, true),
        ("skipped_old", skipped_old, false),
    ] {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM outbox WHERE seq = $1)")
                .bind(seq)
                .fetch_one(&db.pool)
                .await
                .expect(label);
        assert_eq!(exists, expected, "{label} exists={expected}");
    }
}

/// Выпустить callback-токен на действие в заданный момент.
async fn issue_callback_token(
    pool: &PgPool,
    scope: tasklerq::telegram::callbacks::Scope,
    action: &tasklerq::telegram::bot::model::Action,
    at: DateTime<Utc>,
) -> String {
    let mut conn = pool.acquire().await.expect("connection");
    tasklerq::telegram::callbacks::issue_many(
        &mut conn,
        &[tasklerq::telegram::callbacks::NewToken {
            telegram_user_id: 1,
            household_id: None,
            scope,
            action: action.name(),
            payload: serde_json::to_value(action).expect("payload"),
            version: None,
        }],
        at,
    )
    .await
    .expect("issue")
    .remove(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_keeps_dismiss_tokens_until_the_outbox_cutoff() {
    use tasklerq::auth::tokens::hash_token;
    use tasklerq::telegram::bot::model::Action;
    use tasklerq::telegram::callbacks::Scope;

    let db = support::isolated_db().await;
    let now = Utc::now();
    let config = RetentionConfig {
        outbox_days: 1,
        ..config()
    };

    // «🗑 Убрать» работает, пока жива строка outbox (design 0017, решение 1):
    // его токен хранится до отсечки outbox (не меньше 48 часов), остальные
    // истёкшие токены удаляются как раньше.
    let close = Action::NoticeClose;
    let recent_dismiss =
        issue_callback_token(&db.pool, Scope::Notice, &close, now - Duration::hours(30)).await;
    let old_dismiss =
        issue_callback_token(&db.pool, Scope::Notice, &close, now - Duration::hours(50)).await;
    let screen = issue_callback_token(
        &db.pool,
        Scope::Screen,
        &Action::Refresh,
        now - Duration::hours(30),
    )
    .await;

    let stats = retention::run(&db.pool, &config, now)
        .await
        .expect("retention");
    assert_eq!(stats.purged_callback_tokens, 2);

    for (token, remains) in [
        (&recent_dismiss, true),
        (&old_dismiss, false),
        (&screen, false),
    ] {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM callback_tokens WHERE token_hash = $1)",
        )
        .bind(hash_token(token))
        .fetch_one(&db.pool)
        .await
        .expect("token exists");
        assert_eq!(exists, remains, "token {token} remains={remains}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_worker_skips_the_run_when_the_advisory_lock_is_held() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    sqlx::query(
        "INSERT INTO capture_drafts (
             id, household_id, source, mode, raw_text, status, created_at, expires_at
         )
         VALUES ($1, $2, 'api', 'auto', 'старый черновик', 'pending', $3, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(household.household_id)
    .bind(now - Duration::days(40))
    .execute(&db.pool)
    .await
    .expect("draft");

    let mut holder = db.pool.acquire().await.expect("holder connection");
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(retention::ADVISORY_LOCK_KEY)
        .fetch_one(&mut *holder)
        .await
        .expect("lock");
    assert!(locked, "the test must hold the retention lock");

    let worker = RetentionWorker::new(db.pool.clone(), config());
    let skipped = worker
        .run_once(now)
        .await
        .expect("a held lock must not fail the run");
    assert_eq!(skipped, None);

    let drafts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM capture_drafts WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_one(&db.pool)
            .await
            .expect("drafts");
    assert_eq!(drafts, 1, "a skipped run must not delete anything");

    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(retention::ADVISORY_LOCK_KEY)
        .execute(&mut *holder)
        .await
        .expect("unlock");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_purges_old_admin_codes_and_absolute_expired_sessions() {
    use tasklerq::auth::tokens::hash_token;

    let db = support::isolated_db().await;
    let now = Utc::now();

    // Использованный 8 дней назад — удаляется, 6 дней назад — остаётся.
    insert_admin_code(
        &db.pool,
        &hash_token("used-old"),
        "setup",
        now - Duration::days(10),
        None,
        Some(now - Duration::days(8)),
    )
    .await;
    insert_admin_code(
        &db.pool,
        &hash_token("used-recent"),
        "setup",
        now - Duration::days(10),
        None,
        Some(now - Duration::days(6)),
    )
    .await;

    // Истёкший 8 дней назад — удаляется, 1 день назад — остаётся.
    insert_admin_code(
        &db.pool,
        &hash_token("expired-old"),
        "recovery",
        now - Duration::days(9),
        Some(now - Duration::days(8)),
        None,
    )
    .await;
    insert_admin_code(
        &db.pool,
        &hash_token("expired-recent"),
        "recovery",
        now - Duration::days(2),
        Some(now - Duration::days(1)),
        None,
    )
    .await;

    // Действующий recovery и неиспользованный setup без срока не трогаем.
    insert_admin_code(
        &db.pool,
        &hash_token("active"),
        "recovery",
        now,
        Some(now + Duration::minutes(15)),
        None,
    )
    .await;
    insert_admin_code(
        &db.pool,
        &hash_token("setup-without-expiry"),
        "setup",
        now - Duration::days(60),
        None,
        None,
    )
    .await;

    // Сессия старше абсолютного срока удаляется, даже если заходили недавно;
    // созданная 29 дней назад — остаётся.
    insert_admin_session(
        &db.pool,
        &hash_token("old-session"),
        now - Duration::days(31),
        now - Duration::minutes(1),
    )
    .await;
    insert_admin_session(
        &db.pool,
        &hash_token("recent-session"),
        now - Duration::days(29),
        now,
    )
    .await;
    // Неактивная 10 дней, но младше абсолютного срока: 7 дней неактивности
    // проверяются при обращении к сессии, а не в retention.
    insert_admin_session(
        &db.pool,
        &hash_token("idle-session"),
        now - Duration::days(20),
        now - Duration::days(10),
    )
    .await;

    let stats = retention::run(&db.pool, &config(), now)
        .await
        .expect("retention");

    assert_eq!(stats.purged_admin_codes, 2);
    assert_eq!(stats.purged_admin_sessions, 1);

    for (label, remains) in [
        ("used-old", false),
        ("used-recent", true),
        ("expired-old", false),
        ("expired-recent", true),
        ("active", true),
        ("setup-without-expiry", true),
    ] {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM admin_one_time_codes WHERE code_hash = $1)",
        )
        .bind(hash_token(label))
        .fetch_one(&db.pool)
        .await
        .expect("code exists");
        assert_eq!(exists, remains, "admin code {label}");
    }

    for (label, remains) in [
        ("old-session", false),
        ("recent-session", true),
        ("idle-session", true),
    ] {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM admin_sessions WHERE token_hash = $1)",
        )
        .bind(hash_token(label))
        .fetch_one(&db.pool)
        .await
        .expect("session exists");
        assert_eq!(exists, remains, "admin session {label}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_application_starts_retention_without_telegram() {
    let db = support::isolated_db().await;
    let database_url = db.url.clone();
    let config = Config::from_map([
        ("ENV", "development"),
        ("PUBLIC_BASE_URL", "http://127.0.0.1:18080"),
        ("DATABASE_URL", database_url.as_str()),
        ("TELEGRAM_MODE", "disabled"),
        ("LLM_CAPTURE_ENABLED", "false"),
    ])
    .expect("headless config without a bot token must load");

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let application = build_application(&config, db.pool.clone(), shutdown_rx)
        .await
        .expect("application should build in disabled mode");
    assert_eq!(
        application.workers.len(),
        3,
        "retention, the domain ticker and the Telegram supervisor must run even without Telegram; \
         the supervisor waits for a generation enabled later by a reload"
    );

    shutdown_tx.send(true).expect("shutdown signal");
    for worker in application.workers {
        tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .expect("retention must stop on shutdown")
            .expect("retention task must join");
    }
}

async fn insert_expired_draft(pool: &PgPool, household_id: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO capture_drafts (
             id, household_id, source, mode, raw_text, status, created_at, expires_at
         )
         VALUES ($1, $2, 'api', 'auto', 'просроченный черновик', 'pending', $3, $3)",
    )
    .bind(id)
    .bind(household_id)
    .bind(Utc::now() - Duration::hours(1))
    .execute(pool)
    .await
    .expect("draft");
    id
}

async fn wait_for_draft_status(pool: &PgPool, id: Uuid, wanted: &str) {
    for _ in 0..200 {
        let status: String =
            sqlx::query_scalar("SELECT status::text FROM capture_drafts WHERE id = $1")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("draft status");
        if status == wanted {
            return;
        }
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    panic!("draft {id} did not become {wanted}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_worker_repeats_on_the_configured_interval() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let worker = RetentionWorker::new(db.pool.clone(), config())
        .with_timing(StdDuration::ZERO, StdDuration::from_millis(50));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let handle = tokio::spawn(worker.run(shutdown_rx));

    let first = insert_expired_draft(&db.pool, household.household_id).await;
    wait_for_draft_status(&db.pool, first, "expired").await;

    // Второй прогон через настроенный интервал, без ожидания суток.
    let second = insert_expired_draft(&db.pool, household.household_id).await;
    wait_for_draft_status(&db.pool, second, "expired").await;

    shutdown_tx.send(true).expect("shutdown signal");
    tokio::time::timeout(StdDuration::from_secs(5), handle)
        .await
        .expect("worker must stop on shutdown")
        .expect("worker task must join");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_worker_survives_a_failed_and_a_panicked_run() {
    let db = support::isolated_db().await;
    let worker = RetentionWorker::new(db.pool.clone(), config())
        .with_timing(StdDuration::ZERO, StdDuration::from_millis(20));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let runs = Arc::new(AtomicUsize::new(0));
    let (done_tx, mut done_rx) = mpsc::channel(1);
    let counter = runs.clone();
    let handle = tokio::spawn(worker.run_with(shutdown_rx, move |_now| {
        let run = counter.fetch_add(1, Ordering::SeqCst);
        let done_tx = done_tx.clone();
        async move {
            match run {
                0 => panic!("the first run panics"),
                1 => Err(sqlx::Error::Protocol("the second run fails".into())),
                _ => {
                    let _ = done_tx.send(()).await;
                    Ok(Some(RetentionStats::default()))
                }
            }
        }
    }));

    tokio::time::timeout(StdDuration::from_secs(5), done_rx.recv())
        .await
        .expect("the cycle must survive an error and a panic")
        .expect("the third run must signal");
    assert!(runs.load(Ordering::SeqCst) >= 3);

    shutdown_tx.send(true).expect("shutdown signal");
    tokio::time::timeout(StdDuration::from_secs(5), handle)
        .await
        .expect("worker must stop on shutdown")
        .expect("worker task must join");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_purges_the_original_text_and_its_parts_with_the_draft() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO capture_drafts (
             id, household_id, source, mode, raw_text, raw_parts, status,
             created_at, expires_at
         )
         VALUES ($1, $2, 'telegram', 'draft', 'купить хлеб\nкупить молоко',
                 ARRAY['купить хлеб', 'купить молоко'], 'pending', $3, $3)",
    )
    .bind(id)
    .bind(household.household_id)
    .bind(now - Duration::days(31))
    .execute(&db.pool)
    .await
    .expect("old draft with parts");

    let config = RetentionConfig {
        drafts_days: 30,
        ..config()
    };
    let stats = retention::run(&db.pool, &config, now)
        .await
        .expect("retention");
    assert_eq!(stats.purged_drafts, 1);

    let left: Option<(String, Vec<String>)> =
        sqlx::query_as("SELECT raw_text, raw_parts FROM capture_drafts WHERE id = $1")
            .bind(id)
            .fetch_optional(&db.pool)
            .await
            .expect("draft lookup");
    assert!(
        left.is_none(),
        "raw_text and raw_parts are purged with the draft after 30 days"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_keeps_audit_events_for_the_configured_minimum() {
    use tasklerq::domain::identity::AuditEventType;
    use tasklerq::domain::models::{Actor, ActorType};
    use tasklerq::storage::repositories::audit;

    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");
    let actor = Actor::system(ActorType::System);

    // 89 дней — внутри обещанного минимума журнала; 91 — за настроенным сроком.
    for (age_days, label) in [(89, "kept"), (91, "purged")] {
        audit::record(
            &mut conn,
            Some(household.household_id),
            &actor,
            AuditEventType::AuthFailed,
            serde_json::json!({"label": label}),
            now - Duration::days(age_days),
        )
        .await
        .expect("event");
    }
    drop(conn);

    let config = RetentionConfig {
        audit_days: 90,
        ..config()
    };
    retention::run(&db.pool, &config, now)
        .await
        .expect("retention");

    let labels: Vec<String> = sqlx::query_scalar(
        "SELECT payload->>'label' FROM audit_events
         WHERE household_id = $1 AND payload ? 'label'",
    )
    .bind(household.household_id)
    .fetch_all(&db.pool)
    .await
    .expect("labels");
    assert_eq!(labels, vec!["kept".to_owned()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_purges_old_bulk_operations_with_drafts_cutoff() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let old_id = Uuid::now_v7();
    let recent_id = Uuid::now_v7();

    for (id, created_at) in [
        (old_id, now - Duration::days(8)),
        (recent_id, now - Duration::days(1)),
    ] {
        sqlx::query(
            "INSERT INTO bulk_operations (
                 id, household_id, actor_user_id, actor_type, operation, entries, created_at
             )
             VALUES ($1, $2, $3, 'user', 'complete', '[]'::jsonb, $4)",
        )
        .bind(id)
        .bind(household.household_id)
        .bind(household.owner_id)
        .bind(created_at)
        .execute(&db.pool)
        .await
        .expect("bulk operation");
    }

    let stats = retention::run(&db.pool, &config(), now)
        .await
        .expect("retention");

    assert_eq!(stats.purged_bulk_operations, 1);
    let remaining: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM bulk_operations WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_all(&db.pool)
            .await
            .expect("remaining bulk operations");
    assert_eq!(remaining, vec![recent_id]);
}

#[allow(clippy::too_many_arguments)]
async fn insert_typed_delivery(
    pool: &PgPool,
    household_id: Uuid,
    user_id: Uuid,
    item_id: Option<Uuid>,
    kind: &str,
    occurrence_key: &str,
    status: &str,
    updated_at: DateTime<Utc>,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind, status,
             scheduled_at, deferred, outbox_seq, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6::notification_kind, $7::notification_status,
                 $8, false, NULL, $8, $8)",
    )
    .bind(id)
    .bind(household_id)
    .bind(user_id)
    .bind(item_id)
    .bind(occurrence_key)
    .bind(kind)
    .bind(status)
    .bind(updated_at)
    .execute(pool)
    .await
    .expect("typed delivery");
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_keeps_reminders_for_at_least_9_days() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Задача"),
    )
    .await;

    let rem_5d = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(task.id),
        "reminder",
        "2026-11-01T10:00:00.000000Z#m15",
        "sent",
        now - Duration::days(5),
    )
    .await;
    let rem_10d = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(task.id),
        "reminder",
        "2026-10-25T10:00:00.000000Z#m15",
        "sent",
        now - Duration::days(10),
    )
    .await;
    let digest_5d = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        None,
        "digest",
        "digest:2026-11-01",
        "sent",
        now - Duration::days(5),
    )
    .await;
    let assignment_5d = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(task.id),
        "assignment",
        "event:1",
        "sent",
        now - Duration::days(5),
    )
    .await;
    let snooze_5d = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(task.id),
        "snooze",
        "snooze:1",
        "sent",
        now - Duration::days(5),
    )
    .await;

    let cfg = RetentionConfig {
        outbox_days: 1,
        ..config()
    };
    retention::run(&db.pool, &cfg, now)
        .await
        .expect("retention");

    let remaining: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM notification_deliveries WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_all(&db.pool)
            .await
            .expect("remaining");
    assert!(remaining.contains(&rem_5d), "5d reminder must be kept");
    assert!(
        !remaining.contains(&rem_10d),
        "10d #m15 reminder must be purged"
    );
    assert!(!remaining.contains(&digest_5d), "5d digest must be purged");
    assert!(
        !remaining.contains(&assignment_5d),
        "5d assignment must be purged"
    );
    assert!(!remaining.contains(&snooze_5d), "5d snooze must be purged");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_protects_remind_at_and_overdue_for_open_tasks() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let old = now - Duration::days(15);

    let open_task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Открытая"),
    )
    .await;
    let done_task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Выполненная"),
    )
    .await;
    let deleted_task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Удалённая"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("conn");
    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        done_task.id,
        Some(done_task.version),
        "Europe/Moscow",
        now - Duration::days(1),
    )
    .await
    .expect("complete");
    items::soft_delete(
        &mut conn,
        household.household_id,
        &household.owner(),
        deleted_task.id,
        now - Duration::days(1),
    )
    .await
    .expect("soft_delete");
    drop(conn);

    let open_at = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(open_task.id),
        "reminder",
        "at:2026-10-01T10:00:00.000000Z",
        "sent",
        old,
    )
    .await;
    let open_overdue = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(open_task.id),
        "reminder",
        "2026-10-01T10:00:00.000000Z#overdue:3",
        "sent",
        old,
    )
    .await;
    let done_at = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(done_task.id),
        "reminder",
        "at:2026-10-01T10:00:00.000000Z",
        "sent",
        old,
    )
    .await;
    let done_overdue = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(done_task.id),
        "reminder",
        "2026-10-01T10:00:00.000000Z#overdue:1",
        "sent",
        old,
    )
    .await;
    let del_at = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(deleted_task.id),
        "reminder",
        "at:2026-10-01T10:00:00.000000Z",
        "sent",
        old,
    )
    .await;
    let del_overdue = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(deleted_task.id),
        "reminder",
        "2026-10-01T10:00:00.000000Z#overdue:1",
        "sent",
        old,
    )
    .await;

    let cfg = RetentionConfig {
        outbox_days: 1,
        ..config()
    };
    retention::run(&db.pool, &cfg, now)
        .await
        .expect("retention");

    let remaining: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM notification_deliveries WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_all(&db.pool)
            .await
            .expect("remaining");
    assert!(remaining.contains(&open_at), "open task at: must be kept");
    assert!(
        remaining.contains(&open_overdue),
        "open task #overdue: must be kept"
    );
    assert!(
        !remaining.contains(&done_at),
        "done task at: must be purged"
    );
    assert!(
        !remaining.contains(&done_overdue),
        "done task #overdue: must be purged"
    );
    assert!(
        !remaining.contains(&del_at),
        "deleted task at: must be purged"
    );
    assert!(
        !remaining.contains(&del_overdue),
        "deleted task #overdue: must be purged"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_protects_remind_at_for_future_events_and_purges_past_events() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let old = now - Duration::days(15);

    let mut future_ev_in = support::new_item(household.events_list_id, "Будущее событие");
    future_ev_in.due_at = Some(now + Duration::hours(2));
    let future_ev = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        future_ev_in,
    )
    .await;

    let mut past_ev_in = support::new_item(household.events_list_id, "Прошедшее событие");
    past_ev_in.due_at = Some(now - Duration::hours(3));
    past_ev_in.end_at = Some(now - Duration::hours(2));
    let past_ev = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        past_ev_in,
    )
    .await;

    let mut active_allday_in =
        support::new_item(household.events_list_id, "Сегодняшнее вседневное");
    active_allday_in.due_date = Some(now.date_naive());
    let active_allday = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        active_allday_in,
    )
    .await;

    let mut past_allday_in = support::new_item(household.events_list_id, "Давнее вседневное");
    past_allday_in.due_date = Some(now.date_naive() - Duration::days(3));
    let past_allday = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        past_allday_in,
    )
    .await;

    let future_at = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(future_ev.id),
        "reminder",
        "at:2026-10-01T10:00:00.000000Z",
        "sent",
        old,
    )
    .await;
    let past_at = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(past_ev.id),
        "reminder",
        "at:2026-10-01T10:00:00.000000Z",
        "sent",
        old,
    )
    .await;
    let active_allday_at = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(active_allday.id),
        "reminder",
        "at:2026-10-01T10:00:00.000000Z",
        "sent",
        old,
    )
    .await;
    let past_allday_at = insert_typed_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        Some(past_allday.id),
        "reminder",
        "at:2026-10-01T10:00:00.000000Z",
        "sent",
        old,
    )
    .await;

    let cfg = RetentionConfig {
        outbox_days: 1,
        ..config()
    };
    retention::run(&db.pool, &cfg, now)
        .await
        .expect("retention");

    let remaining: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM notification_deliveries WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_all(&db.pool)
            .await
            .expect("remaining");
    assert!(
        remaining.contains(&future_at),
        "future event at: must be kept"
    );
    assert!(
        remaining.contains(&active_allday_at),
        "current all-day event at: must be kept"
    );
    assert!(
        !remaining.contains(&past_at),
        "past event at: must be purged"
    );
    assert!(
        !remaining.contains(&past_allday_at),
        "past all-day event at: must be purged"
    );
}
