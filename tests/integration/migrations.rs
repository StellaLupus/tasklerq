//! Миграции: advisory lock, идемпотентность и откат сбойной миграции.

use crate::support;

use anyhow::Context;
use axum::http::{Method, StatusCode};
use serde_json::json;
use sqlx::migrate::Migrator;
use sqlx::postgres::PgPoolOptions;
use tasklerq::domain::search::{FilterSpec, SearchFilters};
use tasklerq::storage::migrations::{self, MIGRATOR};
use tasklerq::storage::repositories::{items, lists};
use tokio::process::Command;
use uuid::Uuid;

/// `sqlx::migrate!` не должен отключать advisory lock.
#[test]
fn embedded_migrator_keeps_advisory_locking() {
    assert!(
        MIGRATOR.locking,
        "migrations must run under the sqlx advisory lock"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_runs_apply_each_migration_exactly_once() {
    let db = support::empty_db().await;

    let (first, second) = tokio::join!(migrations::run(&db.pool), migrations::run(&db.pool));
    first.expect("the first parallel migration run should succeed");
    second.expect("the second parallel migration run should succeed");

    let rows: Vec<(i64, i64, bool)> = sqlx::query_as(
        "SELECT version, count(*), bool_and(success)
         FROM _sqlx_migrations
         GROUP BY version
         ORDER BY version",
    )
    .fetch_all(&db.pool)
    .await
    .expect("migration rows");

    let expected: Vec<i64> = MIGRATOR.iter().map(|migration| migration.version).collect();
    let applied: Vec<i64> = rows.iter().map(|(version, _, _)| *version).collect();
    assert_eq!(applied, expected, "every embedded migration is recorded");
    assert!(
        rows.iter()
            .all(|(_, count, success)| *count == 1 && *success),
        "each migration must be applied once and marked successful: {rows:?}"
    );

    migrations::run(&db.pool)
        .await
        .expect("a repeated run is a no-op");
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(&db.pool)
        .await
        .expect("migration count");
    assert_eq!(
        after,
        i64::try_from(expected.len()).expect("version count fits"),
        "a repeated run must not add rows"
    );
    assert!(
        migrations::all_applied(&db.pool)
            .await
            .expect("applied check"),
        "all embedded migrations should be applied"
    );
}

/// Поиск по описанию и подзадачам опирается на trigram-индексы из 0015.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_trigram_indexes_are_created_for_notes_and_subtasks() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let indexes: Vec<(String, String)> = sqlx::query_as(
        "SELECT indexname, indexdef
         FROM pg_indexes
         WHERE schemaname = 'public'
           AND indexname IN ('items_notes_trgm_idx', 'subtasks_title_trgm_idx')
         ORDER BY indexname",
    )
    .fetch_all(&db.pool)
    .await
    .expect("index lookup");

    assert_eq!(
        indexes.len(),
        2,
        "0015 must create both trigram indexes: {indexes:?}"
    );
    for (name, definition) in &indexes {
        assert!(
            definition.contains("USING gin"),
            "{name} must be a GIN index: {definition}"
        );
        assert!(
            definition.contains("gin_trgm_ops"),
            "{name} must use gin_trgm_ops: {definition}"
        );
    }
    let items_notes = indexes
        .iter()
        .find(|(name, _)| name == "items_notes_trgm_idx")
        .expect("items_notes_trgm_idx must exist");
    assert!(
        items_notes.1.contains("notes gin_trgm_ops"),
        "items_notes_trgm_idx must index items.notes: {}",
        items_notes.1
    );
    let subtasks_title = indexes
        .iter()
        .find(|(name, _)| name == "subtasks_title_trgm_idx")
        .expect("subtasks_title_trgm_idx must exist");
    assert!(
        subtasks_title.1.contains("title gin_trgm_ops"),
        "subtasks_title_trgm_idx must index subtasks.title: {}",
        subtasks_title.1
    );
}

/// Household и список задач на схеме до появления kind `events` (0016).
///
/// `support::create_household` создаёт список «Календарь», которого в старой
/// схеме ещё нет, поэтому миграционные тесты с данными до 0016 заводят
/// минимальный household сами.
async fn create_household_before_events(pool: &sqlx::PgPool) -> (Uuid, Uuid, Uuid) {
    let household_id = Uuid::now_v7();
    let owner_id = Uuid::now_v7();
    let tasks_list_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO households (id, name, timezone)
         VALUES ($1, 'Старый household', 'Europe/Moscow')",
    )
    .bind(household_id)
    .execute(pool)
    .await
    .expect("household before 0016");
    sqlx::query(
        "INSERT INTO users (
             id, household_id, telegram_user_id, telegram_chat_id, display_name,
             role, settings
         )
         VALUES ($1, $2, 6500000001, 6500000001, 'Владелец', 'owner', '{}'::jsonb)",
    )
    .bind(owner_id)
    .bind(household_id)
    .execute(pool)
    .await
    .expect("owner before 0016");
    sqlx::query(
        "INSERT INTO lists (
             id, household_id, kind, name, is_default, is_archived, position
         )
         VALUES ($1, $2, 'tasks', 'Задачи', true, false, 0)",
    )
    .bind(tasks_list_id)
    .bind(household_id)
    .execute(pool)
    .await
    .expect("tasks list before 0016");
    (household_id, owner_id, tasks_list_id)
}

/// Household с owner, member и тремя списками по умолчанию на схеме до 0032
/// (`shopping_categories`).
///
/// `support::create_household` вызывает `households::onboard`, который с 0032
/// предзаполняет `shopping_categories`; миграционные тесты с данными до 0032
/// заводят household напрямую, аналогично `create_household_before_events`.
async fn create_household_before_shopping_categories(
    pool: &sqlx::PgPool,
) -> support::TestHousehold {
    let household_id = Uuid::now_v7();
    let owner_id = Uuid::now_v7();
    let member_id = Uuid::now_v7();
    let tasks_list_id = Uuid::now_v7();
    let shopping_list_id = Uuid::now_v7();
    let events_list_id = Uuid::now_v7();

    sqlx::query(
        "INSERT INTO households (id, name, timezone)
         VALUES ($1, 'Household до 0032', 'Europe/Moscow')",
    )
    .bind(household_id)
    .execute(pool)
    .await
    .expect("household before 0032");

    sqlx::query(
        "INSERT INTO users (
             id, household_id, telegram_user_id, telegram_chat_id, display_name,
             role, timezone, settings
         )
         VALUES
             ($1, $3, 6600000001, 6600000001, 'Владелец', 'owner', 'Europe/Moscow', '{}'::jsonb),
             ($2, $3, 6600000002, 6600000002, 'Участник', 'member', 'Europe/Moscow', '{}'::jsonb)",
    )
    .bind(owner_id)
    .bind(member_id)
    .bind(household_id)
    .execute(pool)
    .await
    .expect("users before 0032");

    sqlx::query(
        "INSERT INTO lists (
             id, household_id, kind, name, is_default, is_archived, position
         )
         VALUES
             ($1, $4, 'tasks', 'Задачи', true, false, 0),
             ($2, $4, 'shopping', 'Покупки', true, false, 1),
             ($3, $4, 'events', 'Календарь', true, false, 2)",
    )
    .bind(tasks_list_id)
    .bind(shopping_list_id)
    .bind(events_list_id)
    .bind(household_id)
    .execute(pool)
    .await
    .expect("default lists before 0032");

    support::TestHousehold {
        household_id,
        owner_id,
        member_id,
        tasks_list_id,
        shopping_list_id,
        events_list_id,
    }
}

/// Вставить задачу в таблицу `items` на схеме до 0032 (до появления `category_id`).
async fn insert_item_before_shopping_categories(
    pool: &sqlx::PgPool,
    household_id: Uuid,
    list_id: Uuid,
    created_by_user_id: Uuid,
    title: &str,
    position: i32,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source,
             created_by_user_id, position, version
         )
         VALUES ($1, $2, $3, $4, 'open', 'normal', 'telegram', $5, $6, 1)",
    )
    .bind(id)
    .bind(household_id)
    .bind(list_id)
    .bind(title)
    .bind(created_by_user_id)
    .bind(position)
    .execute(pool)
    .await
    .expect("item before 0032");
    id
}

/// Скопировать встроенные миграции до версии `version` включительно.
fn copy_migrations_through(version: i64, target: &std::path::Path) {
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for entry in std::fs::read_dir(source).expect("migrations directory") {
        let entry = entry.expect("migration entry");
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(prefix) = name.get(..4) else {
            continue;
        };
        let Ok(number) = prefix.parse::<i64>() else {
            continue;
        };
        if number <= version {
            std::fs::copy(entry.path(), target.join(name.as_ref())).expect("copy migration");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screen_visibility_migration_applies_over_existing_rows() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0010-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(10, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0010 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0010 should apply")
        .expect("migrations through 0010");

    // Реалистичные строки до появления `delete` и `buried`: все виды и
    // статусы outbox, а также существующие экраны чатов.
    for (chat, kind, payload, status) in [
        (101, "screen", json!({"html": "<p>экран</p>"}), "pending"),
        (
            101,
            "message",
            json!({"html": "<p>текст</p>", "rich": true}),
            "sent",
        ),
        (
            101,
            "edit",
            json!({"html": "<p>правка</p>", "message_id": 7}),
            "skipped",
        ),
        (102, "screen", json!({"redacted": true}), "dead"),
    ] {
        sqlx::query(
            "INSERT INTO outbox (chat_id, kind, payload, status)
             VALUES ($1, $2::outbox_kind, $3, $4::outbox_status)",
        )
        .bind(chat)
        .bind(kind)
        .bind(payload)
        .bind(status)
        .execute(&db.pool)
        .await
        .expect("existing outbox row");
    }
    sqlx::query(
        "INSERT INTO telegram_views (chat_id, message_id, view_key, state)
         VALUES (101, 7, 'menu', $1), (102, NULL, 'empty', '{}'::jsonb)",
    )
    .bind(json!({"tab": "tasks"}))
    .execute(&db.pool)
    .await
    .expect("existing view");

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0011 must apply over existing data");

    let buried: Vec<(i64, bool)> =
        sqlx::query_as("SELECT chat_id, buried FROM telegram_views ORDER BY chat_id")
            .fetch_all(&db.pool)
            .await
            .expect("views after migration");
    assert_eq!(
        buried,
        vec![(101, false), (102, false)],
        "existing views must be visible after the migration"
    );

    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload)
         VALUES (103, 'delete', $1)
         RETURNING seq",
    )
    .bind(json!({"message_id": 5}))
    .fetch_one(&db.pool)
    .await
    .expect("the new outbox kind must accept a delete row");
    assert!(seq > 0);

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_draft_parts_migration_adds_the_parts_column_and_keeps_old_rows() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0012-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(12, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0012 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0012 should apply")
        .expect("migrations through 0012");

    let (household_id, _, _) = create_household_before_events(&db.pool).await;
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO capture_drafts (
             id, household_id, source, mode, raw_text, status, created_at, expires_at
         )
         VALUES ($1, $2, 'telegram', 'draft', 'старый текст', 'pending', now(), now())",
    )
    .bind(id)
    .bind(household_id)
    .execute(&db.pool)
    .await
    .expect("draft before the migration");

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0013 must apply over existing rows");

    let column: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT data_type, udt_name, is_nullable, column_default
         FROM information_schema.columns
         WHERE table_schema = 'public'
           AND table_name = 'capture_drafts'
           AND column_name = 'raw_parts'",
    )
    .fetch_optional(&db.pool)
    .await
    .expect("column lookup");
    let (data_type, udt_name, is_nullable, default) =
        column.expect("raw_parts must exist on a clean database");
    assert_eq!(data_type, "ARRAY");
    assert_eq!(udt_name, "_text");
    assert_eq!(is_nullable, "NO");
    assert!(
        default.as_deref().unwrap_or_default().contains("'{}'"),
        "the default must be an empty array: {default:?}"
    );

    let raw_parts: Vec<String> =
        sqlx::query_scalar("SELECT raw_parts FROM capture_drafts WHERE id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .expect("old row after the migration");
    assert!(
        raw_parts.is_empty(),
        "existing rows get an empty array, not a backfill: {raw_parts:?}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snooze_origin_migration_keeps_existing_snooze_unbound() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0014-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(13, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0013 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0013 should apply")
        .expect("migrations through 0013");

    let (household_id, owner_id, tasks_list_id) = create_household_before_events(&db.pool).await;
    let item_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version
         )
         VALUES ($1, $2, $3, 'Отложенная задача', 'open', 'normal', 'api', 0, 1)",
    )
    .bind(item_id)
    .bind(household_id)
    .bind(tasks_list_id)
    .execute(&db.pool)
    .await
    .expect("item before 0014");
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, 'snooze:1800000000', 'snooze',
                 'pending', now(), now(), now())",
    )
    .bind(id)
    .bind(household_id)
    .bind(owner_id)
    .bind(item_id)
    .execute(&db.pool)
    .await
    .expect("pending snooze before the migration");

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0014 must apply over an existing pending snooze");

    let origin: Option<String> =
        sqlx::query_scalar("SELECT origin_key FROM notification_deliveries WHERE id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .expect("snooze after the migration");
    assert_eq!(
        origin, None,
        "a snooze created before the migration must stay unbound"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_migration_adds_one_default_calendar_list_and_keeps_existing_lists() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0017-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(16, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0016 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0016 should apply")
        .expect("migrations through 0016");

    // Household и его списки созданы до 0017: два списка по умолчанию и
    // дополнительный чек-лист, чтобы позиция «Календаря» была после них.
    let household_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO households (id, name, timezone)
         VALUES ($1, 'Старый household', 'Europe/Moscow')",
    )
    .bind(household_id)
    .execute(&db.pool)
    .await
    .expect("household before the migration");
    for (kind, name, is_default, position) in [
        ("tasks", "Задачи", true, 0),
        ("shopping", "Покупки", true, 1),
        ("checklist", "Дача", false, 2),
    ] {
        sqlx::query(
            "INSERT INTO lists (
                 id, household_id, kind, name, is_default, is_archived, position
             )
             VALUES ($1, $2, $3::list_kind, $4, $5, false, $6)",
        )
        .bind(Uuid::now_v7())
        .bind(household_id)
        .bind(kind)
        .bind(name)
        .bind(is_default)
        .bind(position)
        .execute(&db.pool)
        .await
        .expect("list before the migration");
    }
    let before_lists: Vec<(Uuid, String, bool, i32)> = sqlx::query_as(
        "SELECT id, kind::text, is_default, position
         FROM lists
         WHERE household_id = $1 AND deleted_at IS NULL
         ORDER BY position, id",
    )
    .bind(household_id)
    .fetch_all(&db.pool)
    .await
    .expect("lists before the migration");
    assert_eq!(before_lists.len(), 3);

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0017 must apply over an existing household");

    let after_lists: Vec<(Uuid, String, bool, i32)> = sqlx::query_as(
        "SELECT id, kind::text, is_default, position
         FROM lists
         WHERE household_id = $1 AND deleted_at IS NULL
         ORDER BY position, id",
    )
    .bind(household_id)
    .fetch_all(&db.pool)
    .await
    .expect("lists after the migration");

    let events: Vec<&(Uuid, String, bool, i32)> = after_lists
        .iter()
        .filter(|(_, kind, _, _)| kind == "events")
        .collect();
    assert_eq!(
        events.len(),
        1,
        "0017 must create exactly one events list: {after_lists:?}"
    );
    let (event_id, _, is_default, position) = events[0];
    assert!(*is_default, "the events list must be the default one");
    assert_eq!(
        *position,
        before_lists
            .iter()
            .map(|(_, _, _, position)| *position)
            .max()
            .expect("existing lists")
            + 1,
        "the events list must go after the existing lists"
    );
    let name: String = sqlx::query_scalar("SELECT name FROM lists WHERE id = $1")
        .bind(event_id)
        .fetch_one(&db.pool)
        .await
        .expect("events list name");
    assert_eq!(name, "Календарь");

    let after_without_events: Vec<(Uuid, String, bool, i32)> = after_lists
        .into_iter()
        .filter(|(_, kind, _, _)| kind != "events")
        .collect();
    assert_eq!(
        after_without_events, before_lists,
        "the migration must keep the existing lists and their positions"
    );

    // sqlx не запускает применённую миграцию второй раз, поэтому проверяем
    // сам запрос вставки: его `NOT EXISTS` не должен создать второй список.
    let migration = include_str!("../../migrations/0017_events.sql");
    let insert = migration
        .split_once("INSERT INTO lists")
        .expect("0017 must contain the list insertion")
        .1
        .trim()
        .trim_end_matches(';');
    sqlx::query(&format!("INSERT INTO lists {insert}"))
        .execute(&db.pool)
        .await
        .expect("the list insertion must be repeatable");
    let events_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM lists
         WHERE household_id = $1 AND kind = 'events' AND deleted_at IS NULL",
    )
    .bind(household_id)
    .fetch_one(&db.pool)
    .await
    .expect("events list count");
    assert_eq!(
        events_count, 1,
        "a repeated list insertion must not create a second events list"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_migration_uses_a_free_name_when_calendar_is_taken() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0017-name-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(16, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0016 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0016 should apply")
        .expect("migrations through 0016");

    let household_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO households (id, name, timezone)
         VALUES ($1, 'Household с занятым именем', 'Europe/Moscow')",
    )
    .bind(household_id)
    .execute(&db.pool)
    .await
    .expect("household before the migration");
    for (kind, name, is_default, position) in [
        ("tasks", "Задачи", true, 0),
        ("shopping", "Покупки", true, 1),
        ("checklist", "календарь", false, 2),
    ] {
        sqlx::query(
            "INSERT INTO lists (
                 id, household_id, kind, name, is_default, is_archived, position
             )
             VALUES ($1, $2, $3::list_kind, $4, $5, false, $6)",
        )
        .bind(Uuid::now_v7())
        .bind(household_id)
        .bind(kind)
        .bind(name)
        .bind(is_default)
        .bind(position)
        .execute(&db.pool)
        .await
        .expect("list before the migration");
    }

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0017 must apply when the household already has «календарь»");

    let events: Vec<(String, bool, i32)> = sqlx::query_as(
        "SELECT name, is_default, position
         FROM lists
         WHERE household_id = $1 AND kind = 'events' AND deleted_at IS NULL
         ORDER BY position, id",
    )
    .bind(household_id)
    .fetch_all(&db.pool)
    .await
    .expect("events lists after the migration");
    assert_eq!(
        events,
        vec![("Календарь (события)".to_owned(), true, 3)],
        "the migration must pick a free name and keep the old lists"
    );

    let calendar: (String, i32) = sqlx::query_as(
        "SELECT name, position FROM lists
         WHERE household_id = $1 AND kind = 'checklist' AND deleted_at IS NULL",
    )
    .bind(household_id)
    .fetch_one(&db.pool)
    .await
    .expect("the existing checklist");
    assert_eq!(
        calendar,
        ("календарь".to_owned(), 2),
        "the existing list must keep its name and position"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn llm_slots_migration_applies_on_a_clean_database() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let columns: Vec<(String, String)> = sqlx::query_as(
        "SELECT column_name, is_nullable
         FROM information_schema.columns
         WHERE table_schema = 'public'
           AND table_name = 'llm_runs'
           AND column_name IN ('slot', 'attempt')
         ORDER BY column_name",
    )
    .fetch_all(&db.pool)
    .await
    .expect("llm_runs columns");

    assert_eq!(
        columns,
        vec![
            ("attempt".to_owned(), "YES".to_owned()),
            ("slot".to_owned(), "YES".to_owned()),
        ],
        "both columns must be nullable for rows written before 0018"
    );

    let check_columns: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT column_name, data_type, is_nullable
         FROM information_schema.columns
         WHERE table_schema = 'public' AND table_name = 'llm_slot_checks'
         ORDER BY ordinal_position",
    )
    .fetch_all(&db.pool)
    .await
    .expect("llm_slot_checks columns");
    let names: Vec<&str> = check_columns
        .iter()
        .map(|(name, _, _)| name.as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "slot",
            "fingerprint",
            "fingerprint_parts",
            "passed",
            "total",
            "p95_ms",
            "report",
            "checked_at",
        ],
        "llm_slot_checks must keep the fingerprint, the counters, p95 and the report"
    );

    let primary_key: Vec<String> = sqlx::query_scalar(
        "SELECT a.attname
         FROM pg_index i
         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY (i.indkey)
         WHERE i.indrelid = 'public.llm_slot_checks'::regclass AND i.indisprimary",
    )
    .fetch_all(&db.pool)
    .await
    .expect("llm_slot_checks primary key");
    assert_eq!(
        primary_key,
        vec!["slot".to_owned()],
        "one row per slot: the slot is the primary key"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn llm_slot_settings_migration_applies_on_a_clean_database() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let columns: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT column_name, data_type, is_nullable
         FROM information_schema.columns
         WHERE table_schema = 'public' AND table_name = 'llm_slot_settings'
         ORDER BY ordinal_position",
    )
    .fetch_all(&db.pool)
    .await
    .expect("llm_slot_settings columns");

    let shape: Vec<(&str, &str, &str)> = columns
        .iter()
        .map(|(name, data_type, nullable)| (name.as_str(), data_type.as_str(), nullable.as_str()))
        .collect();
    assert_eq!(
        shape,
        vec![
            ("slot", "text", "NO"),
            ("titles", "text", "NO"),
            ("updated_at", "timestamp with time zone", "NO"),
        ],
        "one standard per slot, no nullable fields"
    );

    let primary_key: Vec<String> = sqlx::query_scalar(
        "SELECT a.attname
         FROM pg_index i
         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY (i.indkey)
         WHERE i.indrelid = 'public.llm_slot_settings'::regclass AND i.indisprimary",
    )
    .fetch_all(&db.pool)
    .await
    .expect("llm_slot_settings primary key");
    assert_eq!(
        primary_key,
        vec!["slot".to_owned()],
        "one row per slot: the slot is the primary key"
    );

    let titles_default: Option<String> = sqlx::query_scalar(
        "SELECT column_default
         FROM information_schema.columns
         WHERE table_schema = 'public' AND table_name = 'llm_slot_settings'
           AND column_name = 'titles'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("titles default");
    assert!(
        titles_default
            .as_deref()
            .is_some_and(|default| default.contains("strict")),
        "a missing standard must default to strict: {titles_default:?}"
    );

    sqlx::query("INSERT INTO llm_slot_settings (slot, titles) VALUES ('primary', 'normalized')")
        .execute(&db.pool)
        .await
        .expect("a known standard must be accepted");

    let rejected =
        sqlx::query("INSERT INTO llm_slot_settings (slot, titles) VALUES ('fallback', 'loose')")
            .execute(&db.pool)
            .await;
    assert!(
        rejected.is_err(),
        "only strict and normalized are valid standards"
    );

    let blank =
        sqlx::query("INSERT INTO llm_slot_settings (slot, titles) VALUES ('   ', 'strict')")
            .execute(&db.pool)
            .await;
    assert!(blank.is_err(), "a blank slot name must be rejected");

    let duplicate =
        sqlx::query("INSERT INTO llm_slot_settings (slot, titles) VALUES ('primary', 'strict')")
            .execute(&db.pool)
            .await;
    assert!(
        duplicate.is_err(),
        "one row per slot: a duplicate is an error"
    );
}

fn error_code<T>(result: &Result<T, sqlx::Error>) -> Option<String> {
    match result {
        Err(sqlx::Error::Database(database)) => database.code().map(|code| code.into_owned()),
        _ => None,
    }
}

fn error_constraint<T>(result: &Result<T, sqlx::Error>) -> Option<String> {
    match result {
        Err(sqlx::Error::Database(database)) => database.constraint().map(str::to_owned),
        _ => None,
    }
}

/// Отказ именно ожидаемым CHECK, а не любым другим ограничением таблицы.
fn assert_check_violation<T>(result: &Result<T, sqlx::Error>, constraint: &str) {
    assert_eq!(
        error_code(result).as_deref(),
        Some("23514"),
        "the insert must violate a CHECK: {constraint}"
    );
    assert_eq!(
        error_constraint(result).as_deref(),
        Some(constraint),
        "the violated CHECK must be {constraint}"
    );
}

#[allow(clippy::too_many_arguments)]
async fn insert_setting(
    pool: &sqlx::PgPool,
    scope: &str,
    household_id: Option<Uuid>,
    key: &str,
    value: Option<serde_json::Value>,
    secret: Option<Vec<u8>>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO settings (scope, household_id, key, value, secret)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(scope)
    .bind(household_id)
    .bind(key)
    .bind(value)
    .bind(secret)
    .execute(pool)
    .await
    .map(|_| ())
}

/// Таблица `settings`: форма, уровни и ограничения ключа и значения.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_migration_enforces_scope_key_and_secret_rules() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let columns: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT column_name, data_type, is_nullable
         FROM information_schema.columns
         WHERE table_schema = 'public' AND table_name = 'settings'
         ORDER BY ordinal_position",
    )
    .fetch_all(&db.pool)
    .await
    .expect("settings columns");
    let shape: Vec<(&str, &str, &str)> = columns
        .iter()
        .map(|(name, data_type, nullable)| (name.as_str(), data_type.as_str(), nullable.as_str()))
        .collect();
    assert_eq!(
        shape,
        vec![
            ("scope", "text", "NO"),
            ("household_id", "uuid", "YES"),
            ("key", "text", "NO"),
            ("value", "jsonb", "YES"),
            ("secret", "bytea", "YES"),
            ("updated_at", "timestamp with time zone", "NO"),
        ],
        "settings must keep the value and the encrypted secret apart"
    );

    let updated_at_default: Option<String> = sqlx::query_scalar(
        "SELECT column_default
         FROM information_schema.columns
         WHERE table_schema = 'public' AND table_name = 'settings'
           AND column_name = 'updated_at'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("updated_at default");
    assert!(
        updated_at_default
            .as_deref()
            .is_some_and(|default| default.contains("now()")),
        "updated_at must default to now(): {updated_at_default:?}"
    );

    let household_a = Uuid::now_v7();
    let household_b = Uuid::now_v7();
    for (id, name) in [(household_a, "Первый"), (household_b, "Второй")] {
        sqlx::query(
            "INSERT INTO households (id, name, timezone)
             VALUES ($1, $2, 'Europe/Moscow')",
        )
        .bind(id)
        .bind(name)
        .execute(&db.pool)
        .await
        .expect("household");
    }

    insert_setting(
        &db.pool,
        "installation",
        None,
        "llm.enabled",
        Some(json!({"enabled": true})),
        None,
    )
    .await
    .expect("an installation setting is valid");

    let duplicate_installation = insert_setting(
        &db.pool,
        "installation",
        None,
        "llm.enabled",
        Some(json!({"enabled": false})),
        None,
    )
    .await;
    assert_eq!(
        error_code(&duplicate_installation).as_deref(),
        Some("23505"),
        "installation keys must be unique even though household_id is NULL"
    );

    insert_setting(
        &db.pool,
        "household",
        Some(household_a),
        "llm.primary.url",
        Some(json!("https://llm.example/v1")),
        None,
    )
    .await
    .expect("a household setting is valid");

    let duplicate_household = insert_setting(
        &db.pool,
        "household",
        Some(household_a),
        "llm.primary.url",
        Some(json!("https://other.example/v1")),
        None,
    )
    .await;
    assert_eq!(
        error_code(&duplicate_household).as_deref(),
        Some("23505"),
        "a key must be unique within one household"
    );

    insert_setting(
        &db.pool,
        "household",
        Some(household_b),
        "llm.primary.url",
        Some(json!("https://third.example/v1")),
        None,
    )
    .await
    .expect("another household may set the same key");

    insert_setting(
        &db.pool,
        "installation",
        None,
        "llm.primary.url",
        Some(json!("https://installation.example/v1")),
        None,
    )
    .await
    .expect("the installation level may set the same key as a household");

    let both = insert_setting(
        &db.pool,
        "installation",
        None,
        "llm.primary.token",
        Some(json!("plain")),
        Some(vec![0, 1, 2]),
    )
    .await;
    assert_eq!(
        error_code(&both).as_deref(),
        Some("23514"),
        "value and secret are mutually exclusive"
    );

    let neither = insert_setting(
        &db.pool,
        "installation",
        None,
        "llm.primary.token",
        None,
        None,
    )
    .await;
    assert_eq!(
        error_code(&neither).as_deref(),
        Some("23514"),
        "a setting must carry either a value or a secret"
    );

    let installation_with_household = insert_setting(
        &db.pool,
        "installation",
        Some(household_a),
        "llm.daily_quota",
        Some(json!(200)),
        None,
    )
    .await;
    assert_eq!(
        error_code(&installation_with_household).as_deref(),
        Some("23514"),
        "an installation setting must not reference a household"
    );

    let household_without_household = insert_setting(
        &db.pool,
        "household",
        None,
        "llm.daily_quota",
        Some(json!(200)),
        None,
    )
    .await;
    assert_eq!(
        error_code(&household_without_household).as_deref(),
        Some("23514"),
        "a household setting must reference a household"
    );

    let unknown_scope = insert_setting(
        &db.pool,
        "user",
        Some(household_a),
        "llm.daily_quota",
        Some(json!(200)),
        None,
    )
    .await;
    assert_eq!(
        error_code(&unknown_scope).as_deref(),
        Some("23514"),
        "only the installation and household levels exist"
    );

    let blank_key = insert_setting(
        &db.pool,
        "installation",
        None,
        "   ",
        Some(json!(200)),
        None,
    )
    .await;
    assert_eq!(
        error_code(&blank_key).as_deref(),
        Some("23514"),
        "a blank key must be rejected"
    );

    // Настройки household живут вместе с ним, как остальные его данные.
    sqlx::query("DELETE FROM households WHERE id = $1")
        .bind(household_a)
        .execute(&db.pool)
        .await
        .expect("household deletion");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM settings WHERE household_id = $1")
        .bind(household_a)
        .fetch_one(&db.pool)
        .await
        .expect("settings after household deletion");
    assert_eq!(left, 0, "household settings must be deleted with it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn llm_slots_migration_keeps_existing_runs_without_a_slot() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0018-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(17, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0017 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0017 should apply")
        .expect("migrations through 0017");

    let (household_id, owner_id, _) = create_household_before_events(&db.pool).await;
    for (source, mode, status) in [
        ("telegram", "auto", "success"),
        ("ha_voice", "draft", "failure"),
    ] {
        sqlx::query(
            "INSERT INTO llm_runs (
                 id, household_id, user_id, source, mode, prompt_version,
                 status, error_code, latency_ms, input_tokens, output_tokens,
                 created_at
             )
             VALUES ($1, $2, $3, $4::capture_source, $5::capture_mode, 'capture-v3',
                     $6, NULL, 1200, 100, 20, now())",
        )
        .bind(Uuid::now_v7())
        .bind(household_id)
        .bind(owner_id)
        .bind(source)
        .bind(mode)
        .bind(status)
        .execute(&db.pool)
        .await
        .expect("llm run before 0018");
    }

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0018 must apply over existing llm_runs rows");

    let rows_with_slot: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM llm_runs WHERE slot IS NOT NULL OR attempt IS NOT NULL",
    )
    .fetch_one(&db.pool)
    .await
    .expect("old runs after the migration");
    assert_eq!(
        rows_with_slot, 0,
        "rows written before 0018 must keep NULL slot and attempt"
    );

    let table_exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.llm_slot_checks') IS NOT NULL")
            .fetch_one(&db.pool)
            .await
            .expect("llm_slot_checks existence");
    assert!(table_exists, "0018 must create llm_slot_checks");

    sqlx::query(
        "INSERT INTO llm_slot_checks (
             slot, fingerprint, fingerprint_parts, passed, total, p95_ms,
             report, checked_at
         )
         VALUES ('primary', 'abc', '{\"model\":\"m\"}'::jsonb, 20, 22, 3100,
                 '{\"phrases\":[]}'::jsonb, now())",
    )
    .execute(&db.pool)
    .await
    .expect("llm_slot_checks must accept a check result");

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_migration_reports_its_version_rolls_back_and_blocks_readiness() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!("tasklerq-migrations-{}", Uuid::now_v7().simple()));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    std::fs::write(
        dir.join("0001_create_probe.sql"),
        "CREATE TABLE migration_probe (id integer PRIMARY KEY);\n",
    )
    .expect("first migration");
    std::fs::write(
        dir.join("0002_broken.sql"),
        "CREATE TABLE broken_probe (id integer PRIMARY KEY);\n\
         SELECT * FROM missing_table_after_partial_change;\n",
    )
    .expect("second migration");

    let migrator = Migrator::new(dir.as_path())
        .await
        .expect("a runtime migrator should resolve");
    let error = migrator
        .run(&db.pool)
        .await
        .context("database migration failed")
        .expect_err("the broken migration must fail");
    let text = format!("{error:#}");

    assert!(
        text.contains("migration 2"),
        "the error must name the failed migration version: {text}"
    );
    assert!(
        text.contains("missing_table_after_partial_change"),
        "the error must include the database reason: {text}"
    );

    let first_exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.migration_probe') IS NOT NULL")
            .fetch_one(&db.pool)
            .await
            .expect("first table check");
    assert!(first_exists, "the successful migration stays applied");

    let broken_exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.broken_probe') IS NOT NULL")
            .fetch_one(&db.pool)
            .await
            .expect("broken table check");
    assert!(
        !broken_exists,
        "the partial change of the failed migration must be rolled back"
    );

    let rows: Vec<(i64, bool)> =
        sqlx::query_as("SELECT version, success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&db.pool)
            .await
            .expect("migration rows");
    assert_eq!(
        rows,
        vec![(1, true)],
        "the failed migration is not recorded"
    );
    assert!(
        !migrations::all_applied(&db.pool)
            .await
            .expect("applied check"),
        "a database with a failed migration is not ready"
    );

    let app = support::app(&db.pool);
    let (status, _) = support::request(&app, Method::GET, "/health/ready", None, None).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "readiness must fail while migrations are incomplete"
    );

    std::fs::remove_dir_all(&dir).ok();
}

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tasklerq"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_migrate_applies_to_a_fresh_database_and_a_repeat_is_a_noop() {
    let name = format!("migrate_cli_{}", Uuid::now_v7().simple());
    support::create_database(&name).await;
    let url = support::database_url_for(&name).await;

    for attempt in 1..=2 {
        let output = bin()
            .env("DATABASE_URL", &url)
            .env("RUST_LOG", "error")
            .arg("migrate")
            .output()
            .await
            .expect("the migrate CLI should run");
        assert!(
            output.status.success(),
            "migrate run {attempt} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("the migrated database should accept connections");
    let rows: Vec<(i64, i64, bool)> = sqlx::query_as(
        "SELECT version, count(*), bool_and(success)
         FROM _sqlx_migrations
         GROUP BY version
         ORDER BY version",
    )
    .fetch_all(&pool)
    .await
    .expect("migration rows");

    let expected: Vec<i64> = MIGRATOR.iter().map(|migration| migration.version).collect();
    let applied: Vec<i64> = rows.iter().map(|(version, _, _)| *version).collect();
    assert_eq!(applied, expected, "every embedded migration is recorded");
    assert!(
        rows.iter()
            .all(|(_, count, success)| *count == 1 && *success),
        "a repeated CLI run must not apply a migration twice: {rows:?}"
    );
    assert!(
        migrations::all_applied(&pool).await.expect("applied check"),
        "the fresh database is fully migrated"
    );
    pool.close().await;
}

/// Образ без новой миграции стартует на базе, где она уже применена.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_migrate_warns_about_migrations_missing_from_the_image() {
    let name = format!("migrate_future_{}", Uuid::now_v7().simple());
    support::create_database(&name).await;
    let url = support::database_url_for(&name).await;

    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("the new database should accept connections");
    migrations::run(&pool)
        .await
        .expect("the first migration run should succeed");

    // На базе без версий, которых нет в образе, предупреждения быть не должно.
    let clean = bin()
        .env("DATABASE_URL", &url)
        .env("RUST_LOG", "warn")
        .arg("migrate")
        .output()
        .await
        .expect("the migrate CLI should run");
    assert!(
        clean.status.success(),
        "the CLI must run on a clean schema: {}",
        String::from_utf8_lossy(&clean.stderr)
    );
    let clean_stdout = String::from_utf8_lossy(&clean.stdout);
    assert!(
        !clean_stdout.contains("unknown_versions"),
        "a schema with only embedded migrations must not warn: {clean_stdout}"
    );

    sqlx::query(
        "INSERT INTO _sqlx_migrations
             (version, description, success, checksum, execution_time)
         VALUES (99999999999999, 'future', true, '\\x00', 0)",
    )
    .execute(&pool)
    .await
    .expect("a migration unknown to the image should be recorded");

    let output = bin()
        .env("DATABASE_URL", &url)
        .env("RUST_LOG", "warn")
        .arg("migrate")
        .output()
        .await
        .expect("the migrate CLI should run");

    assert!(
        output.status.success(),
        "the CLI must not fail on a newer schema: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| { line.contains("unknown_versions") && line.contains("99999999999999") }),
        "the run must warn about migrations unknown to the image on one line: {stdout}"
    );
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM _sqlx_migrations WHERE version = 99999999999999
         )",
    )
    .fetch_one(&pool)
    .await
    .expect("the unknown migration should still be recorded");
    assert!(
        recorded,
        "the data written by a newer image must stay in the database"
    );
    assert!(
        migrations::all_applied(&pool).await.expect("applied check"),
        "readiness must ignore migrations that are missing from the image"
    );
    pool.close().await;
}

/// Колонки таблицы: имя, тип и допустимость NULL.
async fn table_shape(pool: &sqlx::PgPool, table: &str) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT column_name, data_type, is_nullable
         FROM information_schema.columns
         WHERE table_schema = 'public' AND table_name = $1
         ORDER BY ordinal_position",
    )
    .bind(table)
    .fetch_all(pool)
    .await
    .expect("table columns")
}

async fn insert_admin_account(pool: &sqlx::PgPool, username: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO admin_accounts (id, username, password_hash)
         VALUES ($1, $2, '$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA')",
    )
    .bind(Uuid::now_v7())
    .bind(username)
    .execute(pool)
    .await
    .map(|_| ())
}

async fn insert_one_time_code(
    pool: &sqlx::PgPool,
    purpose: &str,
    household_id: Option<Uuid>,
    code_hash: &str,
    expires_in: Option<&str>,
) -> Result<(), sqlx::Error> {
    let expires_at = expires_in
        .map(|interval| format!("now() + interval '{interval}'"))
        .unwrap_or_else(|| "NULL".to_owned());
    sqlx::query(&format!(
        "INSERT INTO admin_one_time_codes (id, purpose, household_id, code_hash, expires_at)
         VALUES ($1, $2, $3, $4, {expires_at})"
    ))
    .bind(Uuid::now_v7())
    .bind(purpose)
    .bind(household_id)
    .bind(code_hash)
    .execute(pool)
    .await
    .map(|_| ())
}

/// 64 hex-символа, как SHA-256 в нижнем регистре.
fn code_hash(fill: char) -> String {
    fill.to_string().repeat(64)
}

/// Таблицы консоли: форма колонок и новые значения `audit_event_type`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_console_migration_creates_tables_and_audit_values() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let accounts = table_shape(&db.pool, "admin_accounts").await;
    let accounts: Vec<(&str, &str, &str)> = accounts
        .iter()
        .map(|(name, data_type, nullable)| (name.as_str(), data_type.as_str(), nullable.as_str()))
        .collect();
    assert_eq!(
        accounts,
        vec![
            ("id", "uuid", "NO"),
            ("username", "text", "NO"),
            ("password_hash", "text", "NO"),
            ("created_at", "timestamp with time zone", "NO"),
            ("password_changed_at", "timestamp with time zone", "NO"),
            ("telegram_user_id", "bigint", "YES"),
            ("pending_telegram_user_id", "bigint", "YES"),
            ("pending_telegram_name", "text", "YES"),
            ("telegram_name", "text", "YES"),
            ("console_origin", "text", "YES"),
        ],
        "admin_accounts must keep the design fields, always have a password, \
         and carry the optional Telegram binding"
    );

    let sessions = table_shape(&db.pool, "admin_sessions").await;
    let sessions: Vec<(&str, &str, &str)> = sessions
        .iter()
        .map(|(name, data_type, nullable)| (name.as_str(), data_type.as_str(), nullable.as_str()))
        .collect();
    assert_eq!(
        sessions,
        vec![
            ("id", "uuid", "NO"),
            ("token_hash", "text", "NO"),
            ("created_at", "timestamp with time zone", "NO"),
            ("last_seen_at", "timestamp with time zone", "NO"),
        ],
        "7 and 30 day limits are computed from created_at and last_seen_at"
    );

    let codes = table_shape(&db.pool, "admin_one_time_codes").await;
    let codes: Vec<(&str, &str, &str)> = codes
        .iter()
        .map(|(name, data_type, nullable)| (name.as_str(), data_type.as_str(), nullable.as_str()))
        .collect();
    assert_eq!(
        codes,
        vec![
            ("id", "uuid", "NO"),
            ("purpose", "text", "NO"),
            ("household_id", "uuid", "YES"),
            ("code_hash", "text", "NO"),
            ("expires_at", "timestamp with time zone", "YES"),
            ("used_at", "timestamp with time zone", "YES"),
            ("created_at", "timestamp with time zone", "NO"),
        ],
        "a one-time code may carry no household and no expiry yet"
    );

    let values: Vec<String> =
        sqlx::query_scalar("SELECT unnest(enum_range(NULL::audit_event_type))::text")
            .fetch_all(&db.pool)
            .await
            .expect("audit_event_type values");
    for expected in [
        "admin_login",
        "admin_login_failed",
        "admin_setup_code_failed",
        "admin_account_created",
        "admin_password_changed",
        "admin_recovery_issued",
        "admin_setting_changed",
    ] {
        assert!(
            values.iter().any(|value| value == expected),
            "audit_event_type must contain {expected}: {values:?}"
        );
    }
}

/// Учётка: ровно одна строка, непустое имя.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_accounts_migration_allows_a_single_account() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    insert_admin_account(&db.pool, "admin")
        .await
        .expect("the first account is valid");

    let second = insert_admin_account(&db.pool, "another").await;
    assert_eq!(
        error_code(&second).as_deref(),
        Some("23505"),
        "the database must allow only one administrator account"
    );

    let blank = insert_admin_account(&db.pool, "   ").await;
    assert_eq!(
        error_code(&blank).as_deref(),
        Some("23514"),
        "a blank username must be rejected"
    );

    let accounts: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_accounts")
        .fetch_one(&db.pool)
        .await
        .expect("accounts");
    assert_eq!(accounts, 1, "the rejected rows must not be stored");
}

/// Одноразовые коды: назначения, срок, household и уникальность хеша.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_one_time_codes_migration_enforces_purpose_expiry_and_household() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    insert_one_time_code(&db.pool, "setup", None, &code_hash('a'), None)
        .await
        .expect("a setup code has no household and no expiry");

    insert_one_time_code(
        &db.pool,
        "recovery",
        None,
        &code_hash('b'),
        Some("15 minutes"),
    )
    .await
    .expect("a recovery code lives 15 minutes");

    let unknown =
        insert_one_time_code(&db.pool, "magic", None, &code_hash('c'), Some("15 minutes")).await;
    assert_check_violation(&unknown, "admin_one_time_codes_purpose");

    let household_id = Uuid::now_v7();
    sqlx::query("INSERT INTO households (id, name, timezone) VALUES ($1, 'Дом', 'Europe/Moscow')")
        .bind(household_id)
        .execute(&db.pool)
        .await
        .expect("household");

    let setup_with_household =
        insert_one_time_code(&db.pool, "setup", Some(household_id), &code_hash('d'), None).await;
    assert_check_violation(
        &setup_with_household,
        "admin_one_time_codes_purpose_household",
    );

    let recovery_without_expiry =
        insert_one_time_code(&db.pool, "recovery", None, &code_hash('e'), None).await;
    assert_check_violation(&recovery_without_expiry, "admin_one_time_codes_expiry");

    let duplicate = insert_one_time_code(
        &db.pool,
        "recovery",
        None,
        &code_hash('b'),
        Some("15 minutes"),
    )
    .await;
    assert_eq!(
        error_code(&duplicate).as_deref(),
        Some("23505"),
        "a code hash must be unique"
    );

    let raw_code = insert_one_time_code(&db.pool, "setup", None, "A3f-_code", None).await;
    assert_check_violation(&raw_code, "admin_one_time_codes_code_hash_check");

    // В 0013 строку с household вставить нельзя, поэтому проверяем определение
    // внешнего ключа по каталогу: 0014 будет выпускать коды household, и они
    // должны уходить вместе с ним.
    let foreign_key: Option<String> = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid)
         FROM pg_constraint
         WHERE conrelid = 'admin_one_time_codes'::regclass AND contype = 'f'",
    )
    .fetch_optional(&db.pool)
    .await
    .expect("foreign key definition");
    let foreign_key = foreign_key.expect("admin_one_time_codes must reference households");
    assert!(
        foreign_key.contains("REFERENCES households(id)")
            && foreign_key.contains("ON DELETE CASCADE"),
        "household codes must be deleted with the household: {foreign_key}"
    );
}

/// Срок одноразового кода должен быть позже его создания.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_one_time_codes_migration_requires_expiry_after_creation() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    for (fill, offset) in [('a', "now()"), ('b', "now() - interval '1 minute'")] {
        let expired = sqlx::query(&format!(
            "INSERT INTO admin_one_time_codes (id, purpose, code_hash, expires_at, created_at)
             VALUES ($1, 'recovery', $2, {offset}, now())"
        ))
        .bind(Uuid::now_v7())
        .bind(code_hash(fill))
        .execute(&db.pool)
        .await;
        assert_check_violation(&expired, "admin_one_time_codes_expiry_after_creation");
    }

    let valid = sqlx::query(
        "INSERT INTO admin_one_time_codes (id, purpose, code_hash, created_at, expires_at)
         VALUES ($1, 'recovery', $2, now() - interval '1 minute', now() + interval '14 minutes')",
    )
    .bind(Uuid::now_v7())
    .bind(code_hash('c'))
    .execute(&db.pool)
    .await;
    assert!(
        valid.is_ok(),
        "a recovery code created in the past may still be valid: {valid:?}"
    );
}

/// Сессии: уникальный хеш токена и порядок времён.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_sessions_migration_requires_a_unique_token_hash() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let hash = code_hash('f');
    sqlx::query("INSERT INTO admin_sessions (id, token_hash) VALUES ($1, $2)")
        .bind(Uuid::now_v7())
        .bind(&hash)
        .execute(&db.pool)
        .await
        .expect("a session with a SHA-256 token hash is valid");

    let duplicate = sqlx::query("INSERT INTO admin_sessions (id, token_hash) VALUES ($1, $2)")
        .bind(Uuid::now_v7())
        .bind(&hash)
        .execute(&db.pool)
        .await;
    assert_eq!(
        error_code(&duplicate).as_deref(),
        Some("23505"),
        "a token hash must be unique"
    );

    let raw_token = sqlx::query("INSERT INTO admin_sessions (id, token_hash) VALUES ($1, $2)")
        .bind(Uuid::now_v7())
        .bind("c2Vzc2lvbi10b2tlbi1pcy1ub3QtaGFzaGVk")
        .execute(&db.pool)
        .await;
    assert_eq!(
        error_code(&raw_token).as_deref(),
        Some("23514"),
        "the raw token must not fit the hash column"
    );

    let earlier_seen = sqlx::query(
        "INSERT INTO admin_sessions (id, token_hash, created_at, last_seen_at)
         VALUES ($1, $2, now(), now() - interval '1 minute')",
    )
    .bind(Uuid::now_v7())
    .bind(code_hash('e'))
    .execute(&db.pool)
    .await;
    assert_eq!(
        error_code(&earlier_seen).as_deref(),
        Some("23514"),
        "a session cannot be last seen before it was created"
    );
}

/// Новые события аудита пишутся и читаются через `AuditEventType`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_console_migration_round_trips_new_audit_events() {
    use tasklerq::domain::identity::AuditEventType;

    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let expected = [
        AuditEventType::AdminLogin,
        AuditEventType::AdminLoginFailed,
        AuditEventType::AdminSetupCodeFailed,
        AuditEventType::AdminAccountCreated,
        AuditEventType::AdminPasswordChanged,
        AuditEventType::AdminRecoveryIssued,
        AuditEventType::AdminSettingChanged,
        AuditEventType::AdminTelegramLinked,
        AuditEventType::AdminTelegramUnlinked,
    ];
    for event_type in expected {
        sqlx::query(
            "INSERT INTO audit_events (id, household_id, actor_user_id, actor_type,
                                       event_type, payload)
             VALUES ($1, NULL, NULL, 'system', $2, '{}'::jsonb)",
        )
        .bind(Uuid::now_v7())
        .bind(event_type)
        .execute(&db.pool)
        .await
        .unwrap_or_else(|error| {
            panic!(
                "{} must be writable after the migration: {error}",
                event_type.as_str()
            )
        });
    }

    let stored: Vec<AuditEventType> = sqlx::query_scalar(
        "SELECT event_type FROM audit_events
         WHERE event_type::text LIKE 'admin\\_%'
         ORDER BY event_type::text",
    )
    .fetch_all(&db.pool)
    .await
    .expect("admin audit events");

    let mut stored: Vec<&str> = stored
        .iter()
        .map(|event_type| event_type.as_str())
        .collect();
    let mut expected: Vec<&str> = expected
        .iter()
        .map(|event_type| event_type.as_str())
        .collect();
    stored.sort_unstable();
    expected.sort_unstable();
    assert_eq!(stored, expected);
}

/// 0014: `owner_claim` — единственное назначение с household.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_telegram_migration_binds_codes_to_purposes_and_households() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let household_id = Uuid::now_v7();
    sqlx::query("INSERT INTO households (id, name, timezone) VALUES ($1, 'Дом', 'Europe/Moscow')")
        .bind(household_id)
        .execute(&db.pool)
        .await
        .expect("household");

    insert_one_time_code(
        &db.pool,
        "owner_claim",
        Some(household_id),
        &code_hash('1'),
        Some("24 hours"),
    )
    .await
    .expect("a claim code may point at a household without an owner");

    insert_one_time_code(
        &db.pool,
        "owner_claim",
        None,
        &code_hash('2'),
        Some("24 hours"),
    )
    .await
    .expect("a claim code of an empty single installation has no household");

    insert_one_time_code(
        &db.pool,
        "telegram_link",
        None,
        &code_hash('3'),
        Some("15 minutes"),
    )
    .await
    .expect("a telegram link code is installation-wide");

    insert_one_time_code(&db.pool, "setup", None, &code_hash('4'), None)
        .await
        .expect("setup still lives without an expiry and a household");

    // У `owner_claim` household — дом или NULL; у остальных назначений его нет.
    for (fill, purpose) in [('5', "telegram_link"), ('6', "setup"), ('7', "recovery")] {
        let with_household = insert_one_time_code(
            &db.pool,
            purpose,
            Some(household_id),
            &code_hash(fill),
            Some("15 minutes"),
        )
        .await;
        assert_check_violation(&with_household, "admin_one_time_codes_purpose_household");
    }

    let unknown =
        insert_one_time_code(&db.pool, "magic", None, &code_hash('8'), Some("15 minutes")).await;
    assert_check_violation(&unknown, "admin_one_time_codes_purpose");

    for (fill, purpose) in [('9', "telegram_link"), ('a', "owner_claim")] {
        let without_expiry =
            insert_one_time_code(&db.pool, purpose, None, &code_hash(fill), None).await;
        assert_check_violation(&without_expiry, "admin_one_time_codes_expiry");
    }
}

/// 0014: привязка Telegram и кандидат на привязку у единственной учётки.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_telegram_migration_enforces_the_telegram_binding() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    insert_admin_account(&db.pool, "admin")
        .await
        .expect("the account is created before the binding");

    sqlx::query(
        "UPDATE admin_accounts
         SET telegram_user_id = 7000000001, telegram_name = 'Администратор'",
    )
    .execute(&db.pool)
    .await
    .expect("a confirmed telegram id is stored with its name");
    sqlx::query("UPDATE admin_accounts SET telegram_user_id = NULL, telegram_name = NULL")
        .execute(&db.pool)
        .await
        .expect("NULL stays the unbound state");

    // Подтверждённый id и его имя тоже задаются только вместе.
    let only_bound_id = sqlx::query("UPDATE admin_accounts SET telegram_user_id = 7000000003")
        .execute(&db.pool)
        .await;
    assert_check_violation(&only_bound_id, "admin_accounts_telegram_name");

    let only_bound_name = sqlx::query("UPDATE admin_accounts SET telegram_name = 'Без id'")
        .execute(&db.pool)
        .await;
    assert_check_violation(&only_bound_name, "admin_accounts_telegram_name");

    sqlx::query(
        "UPDATE admin_accounts
         SET telegram_user_id = 7000000003, telegram_name = 'Администратор'",
    )
    .execute(&db.pool)
    .await
    .expect("a confirmed telegram id and name are stored together");

    // Кандидат и его имя задаются только вместе.
    let only_id = sqlx::query("UPDATE admin_accounts SET pending_telegram_user_id = 7000000002")
        .execute(&db.pool)
        .await;
    assert_check_violation(&only_id, "admin_accounts_pending_telegram");

    let only_name = sqlx::query("UPDATE admin_accounts SET pending_telegram_name = 'Кандидат'")
        .execute(&db.pool)
        .await;
    assert_check_violation(&only_name, "admin_accounts_pending_telegram");

    sqlx::query(
        "UPDATE admin_accounts
         SET pending_telegram_user_id = 7000000002, pending_telegram_name = 'Кандидат'",
    )
    .execute(&db.pool)
    .await
    .expect("the pending candidate is stored with its name");

    sqlx::query(
        "UPDATE admin_accounts
         SET pending_telegram_user_id = NULL, pending_telegram_name = NULL,
             console_origin = 'http://192.168.1.10:8080'",
    )
    .execute(&db.pool)
    .await
    .expect("both pending fields may be cleared and the console origin stored");

    // Учётка одна на инсталляцию, поэтому второй строки для проверки
    // уникальности telegram_user_id нет. Проверяем сам уникальный индекс по
    // каталогу, а затем внутри транзакции временно снимаем индекс-одиночку:
    // повторная привязка того же id должна упереться именно в уникальность
    // telegram_user_id. Откат возвращает схему и единственную строку.
    let index_definition: Option<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes
         WHERE schemaname = 'public' AND tablename = 'admin_accounts'
           AND indexname = 'admin_accounts_telegram_user_id_idx'",
    )
    .fetch_optional(&db.pool)
    .await
    .expect("telegram index lookup");
    let index_definition =
        index_definition.expect("0014 must create a unique index on telegram_user_id");
    assert!(
        index_definition.starts_with("CREATE UNIQUE INDEX")
            && index_definition.contains("(telegram_user_id)"),
        "telegram_user_id must be unique: {index_definition}"
    );

    sqlx::query("UPDATE admin_accounts SET telegram_user_id = 7000000001")
        .execute(&db.pool)
        .await
        .expect("a confirmed telegram id before the duplicate attempt");

    let mut tx = db.pool.begin().await.expect("transaction");
    sqlx::query("DROP INDEX admin_accounts_singleton_idx")
        .execute(&mut *tx)
        .await
        .expect("the singleton index is dropped inside the transaction");
    let duplicate = sqlx::query(
        "INSERT INTO admin_accounts
             (id, username, password_hash, telegram_user_id, telegram_name)
         VALUES ($1, 'second', '$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA',
                 7000000001, 'Второй')",
    )
    .bind(Uuid::now_v7())
    .execute(&mut *tx)
    .await;
    assert_eq!(
        error_code(&duplicate).as_deref(),
        Some("23505"),
        "two accounts must not share one telegram id"
    );
    tx.rollback().await.expect("rollback");

    let accounts: Vec<(String, Option<i64>)> =
        sqlx::query_as("SELECT username, telegram_user_id FROM admin_accounts ORDER BY username")
            .fetch_all(&db.pool)
            .await
            .expect("accounts after the rollback");
    assert_eq!(
        accounts,
        vec![("admin".to_owned(), Some(7000000001))],
        "the rollback must keep the single account and its binding"
    );
}

/// 0014: значения аудита привязки Telegram.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_telegram_migration_adds_audit_values() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let values: Vec<String> =
        sqlx::query_scalar("SELECT unnest(enum_range(NULL::audit_event_type))::text")
            .fetch_all(&db.pool)
            .await
            .expect("audit_event_type values");
    for expected in ["admin_telegram_linked", "admin_telegram_unlinked"] {
        assert!(
            values.iter().any(|value| value == expected),
            "audit_event_type must contain {expected}: {values:?}"
        );
    }
}

/// 0023: значение аудита выгрузки household.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_export_migration_adds_audit_value() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let values: Vec<String> =
        sqlx::query_scalar("SELECT unnest(enum_range(NULL::audit_event_type))::text")
            .fetch_all(&db.pool)
            .await
            .expect("audit_event_type values");
    assert!(
        values.iter().any(|value| value == "household_exported"),
        "audit_event_type must contain household_exported: {values:?}"
    );
}

/// 0014 применяется поверх базы 0021 и не теряет учётку и действующие коды.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_telegram_migration_keeps_existing_admin_rows() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0021-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(21, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0021 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0021 should apply")
        .expect("migrations through 0021");

    insert_admin_account(&db.pool, "admin")
        .await
        .expect("the account exists before 0014");
    let recovery_hash = code_hash('f');
    insert_one_time_code(
        &db.pool,
        "recovery",
        None,
        &recovery_hash,
        Some("15 minutes"),
    )
    .await
    .expect("an active recovery code exists before 0014");

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0014 must apply over existing admin rows");

    let account: (
        String,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT username, telegram_user_id, pending_telegram_user_id,
                pending_telegram_name, console_origin
         FROM admin_accounts",
    )
    .fetch_one(&db.pool)
    .await
    .expect("the account after 0014");
    assert_eq!(
        account,
        ("admin".to_owned(), None, None, None, None),
        "the existing account stays and the new fields start empty"
    );

    let code: (String, Option<Uuid>) = sqlx::query_as(
        "SELECT purpose, household_id FROM admin_one_time_codes WHERE code_hash = $1",
    )
    .bind(&recovery_hash)
    .fetch_one(&db.pool)
    .await
    .expect("the recovery code after 0014");
    assert_eq!(
        (code.0.as_str(), code.1),
        ("recovery", None),
        "the existing recovery code keeps its purpose and household"
    );

    insert_one_time_code(
        &db.pool,
        "owner_claim",
        None,
        &code_hash('e'),
        Some("24 hours"),
    )
    .await
    .expect("the new purposes are accepted after the migration");

    std::fs::remove_dir_all(&dir).ok();
}

/// 0024: колонка носителя клавиатуры и вид outbox `keyboard`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telegram_keyboard_migration_adds_column_and_kind() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let views = table_shape(&db.pool, "telegram_views").await;
    let views: Vec<(&str, &str, &str)> = views
        .iter()
        .map(|(name, data_type, nullable)| (name.as_str(), data_type.as_str(), nullable.as_str()))
        .collect();
    assert_eq!(
        views,
        vec![
            ("chat_id", "bigint", "NO"),
            ("message_id", "bigint", "YES"),
            ("view_key", "text", "NO"),
            ("state", "jsonb", "NO"),
            ("updated_at", "timestamp with time zone", "NO"),
            ("buried", "boolean", "NO"),
            ("keyboard_message_id", "bigint", "YES"),
        ],
        "telegram_views must keep the old columns and carry the nullable \
         keyboard carrier id without a default"
    );

    let values: Vec<String> = sqlx::query_scalar(
        "SELECT e.enumlabel
         FROM pg_enum e
         JOIN pg_type t ON t.oid = e.enumtypid
         WHERE t.typname = 'outbox_kind'
         ORDER BY e.enumsortorder",
    )
    .fetch_all(&db.pool)
    .await
    .expect("outbox_kind values");
    assert_eq!(
        values,
        vec!["screen", "message", "edit", "delete", "keyboard"],
        "outbox_kind must keep the old kinds and gain keyboard"
    );
}

/// 0024 применяется поверх базы с данными до 0023: вид чата сохраняется,
/// носителя клавиатуры у него ещё нет.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telegram_keyboard_migration_applies_over_existing_rows() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0023-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(23, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0023 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0023 should apply")
        .expect("migrations through 0023");

    sqlx::query(
        "INSERT INTO telegram_views (chat_id, message_id, view_key, state)
         VALUES (201, 9, 'menu', $1)",
    )
    .bind(json!({"tab": "tasks"}))
    .execute(&db.pool)
    .await
    .expect("existing view before 0024");

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0024 must apply over existing data");

    let view: (i64, Option<i64>, String, Option<i64>, bool) = sqlx::query_as(
        "SELECT chat_id, message_id, view_key, keyboard_message_id, buried
         FROM telegram_views",
    )
    .fetch_one(&db.pool)
    .await
    .expect("the view after 0024");
    assert_eq!(
        view,
        (201, Some(9), "menu".to_owned(), None, false),
        "the existing view stays and has no keyboard carrier yet"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// 0025: колонки уборки уведомлений — нужного типа, nullable, без значения
/// по умолчанию.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notice_cleanup_migration_adds_nullable_columns() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let columns = table_shape(&db.pool, "notification_deliveries").await;
    for (name, data_type) in [
        ("dismissed_at", "timestamp with time zone"),
        ("replaces_message_id", "bigint"),
    ] {
        let column = columns
            .iter()
            .find(|(column, _, _)| column == name)
            .unwrap_or_else(|| panic!("{name} must exist on notification_deliveries"));
        assert_eq!(column.1, data_type, "{name} must have the design type");
        assert_eq!(column.2, "YES", "{name} must be nullable");
    }

    let defaults: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT column_name, column_default
         FROM information_schema.columns
         WHERE table_schema = 'public'
           AND table_name = 'notification_deliveries'
           AND column_name IN ('dismissed_at', 'replaces_message_id')
         ORDER BY column_name",
    )
    .fetch_all(&db.pool)
    .await
    .expect("column defaults");
    assert_eq!(
        defaults,
        vec![
            ("dismissed_at".to_owned(), None),
            ("replaces_message_id".to_owned(), None),
        ],
        "the cleanup columns must have no default"
    );
}

/// 0025 применяется поверх базы с данными до 0024: уже отправленное
/// уведомление считается неубранным, прежний snooze остаётся с пустым полем
/// заменяемого сообщения.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notice_cleanup_migration_keeps_existing_deliveries_undismissed() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0024-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(24, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0024 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0024 should apply")
        .expect("migrations through 0024");

    let (household_id, owner_id, tasks_list_id) = create_household_before_events(&db.pool).await;
    let item_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version
         )
         VALUES ($1, $2, $3, 'Задача с уведомлением', 'open', 'normal', 'api', 0, 1)",
    )
    .bind(item_id)
    .bind(household_id)
    .bind(tasks_list_id)
    .execute(&db.pool)
    .await
    .expect("item before 0025");
    let sent_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, '2026-11-20T09:00:00+00:00', 'reminder',
                 'sent', now(), now(), now())",
    )
    .bind(sent_id)
    .bind(household_id)
    .bind(owner_id)
    .bind(item_id)
    .execute(&db.pool)
    .await
    .expect("sent reminder before the migration");
    let snooze_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, 'snooze:1800000000', 'snooze',
                 'pending', now(), now(), now())",
    )
    .bind(snooze_id)
    .bind(household_id)
    .bind(owner_id)
    .bind(item_id)
    .execute(&db.pool)
    .await
    .expect("pending snooze before the migration");

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0025 must apply over existing deliveries");

    for (id, kind, status) in [
        (sent_id, "reminder", "sent"),
        (snooze_id, "snooze", "pending"),
    ] {
        let row: (String, String, Option<String>, Option<i64>) = sqlx::query_as(
            "SELECT kind::text, status::text, dismissed_at::text, replaces_message_id
             FROM notification_deliveries
             WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .expect("delivery after the migration");
        assert_eq!(
            row,
            (kind.to_owned(), status.to_owned(), None, None),
            "existing deliveries stay unchanged: a sent notification is not \
             dismissed and an old snooze has no message to replace"
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// 0026 применяется поверх базы с данными до 0025: уже отправленное
/// уведомление считается незакрытым; причина закрытия ограничена CHECK,
/// удаление события выполнения обнуляет ссылку, не трогая доставку.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notice_closed_migration_keeps_existing_deliveries_unclosed() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0025-closed-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(25, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0025 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0025 should apply")
        .expect("migrations through 0025");

    let (household_id, owner_id, tasks_list_id) = create_household_before_events(&db.pool).await;
    let item_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version
         )
         VALUES ($1, $2, $3, 'Задача с уведомлением', 'open', 'normal', 'api', 0, 1)",
    )
    .bind(item_id)
    .bind(household_id)
    .bind(tasks_list_id)
    .execute(&db.pool)
    .await
    .expect("item before 0026");
    let sent_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, '2026-11-20T09:00:00+00:00', 'reminder',
                 'sent', now(), now(), now())",
    )
    .bind(sent_id)
    .bind(household_id)
    .bind(owner_id)
    .bind(item_id)
    .execute(&db.pool)
    .await
    .expect("sent reminder before the migration");

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0026 must apply over existing deliveries");

    let row: (Option<String>, Option<String>, Option<Uuid>) = sqlx::query_as(
        "SELECT closed_at::text, closed_reason, closed_by_event
         FROM notification_deliveries
         WHERE id = $1",
    )
    .bind(sent_id)
    .fetch_one(&db.pool)
    .await
    .expect("delivery after the migration");
    assert_eq!(
        row,
        (None, None, None),
        "a notification sent before the migration must stay unclosed"
    );

    let index: Option<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes
         WHERE schemaname = 'public' AND tablename = 'notification_deliveries'
           AND indexname = 'notification_deliveries_sent_idx'",
    )
    .fetch_optional(&db.pool)
    .await
    .expect("sent index lookup");
    let index = index.expect("0026 must create the partial index for the sync step");
    assert!(
        index.contains("(updated_at)") && index.contains("status = 'sent'"),
        "the index must cover updated_at of sent deliveries only: {index}"
    );

    let unknown_reason =
        sqlx::query("UPDATE notification_deliveries SET closed_reason = 'other' WHERE id = $1")
            .bind(sent_id)
            .execute(&db.pool)
            .await;
    assert_check_violation(&unknown_reason, "notification_deliveries_closed_reason");

    for reason in ["completed", "assigned"] {
        sqlx::query(
            "UPDATE notification_deliveries
             SET closed_at = now(), closed_reason = $2
             WHERE id = $1",
        )
        .bind(sent_id)
        .bind(reason)
        .execute(&db.pool)
        .await
        .unwrap_or_else(|error| panic!("closed_reason = '{reason}' must be accepted: {error}"));
    }

    let event_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO item_events (
             id, household_id, item_id, actor_user_id, actor_type, event_type
         )
         VALUES ($1, $2, $3, $4, 'user', 'completed')",
    )
    .bind(event_id)
    .bind(household_id)
    .bind(item_id)
    .bind(owner_id)
    .execute(&db.pool)
    .await
    .expect("completion event");
    sqlx::query(
        "UPDATE notification_deliveries
         SET closed_at = now(), closed_reason = 'completed', closed_by_event = $2
         WHERE id = $1",
    )
    .bind(sent_id)
    .bind(event_id)
    .execute(&db.pool)
    .await
    .expect("closing the delivery by a completion event");

    sqlx::query("DELETE FROM item_events WHERE id = $1")
        .bind(event_id)
        .execute(&db.pool)
        .await
        .expect("completion event deletion");
    let row: (String, Option<Uuid>) = sqlx::query_as(
        "SELECT closed_reason, closed_by_event
         FROM notification_deliveries
         WHERE id = $1",
    )
    .bind(sent_id)
    .fetch_one(&db.pool)
    .await
    .expect("the delivery must survive the event deletion");
    assert_eq!(
        row,
        ("completed".to_owned(), None),
        "the event deletion clears only the reference, the delivery stays closed"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// 0027: колонки снимка сводки — нужного типа, nullable, без значения
/// по умолчанию.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn digest_snapshot_migration_adds_nullable_columns() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let columns = table_shape(&db.pool, "notification_deliveries").await;
    for (name, data_type) in [("digest_items", "jsonb"), ("digest_hash", "text")] {
        let column = columns
            .iter()
            .find(|(column, _, _)| column == name)
            .unwrap_or_else(|| panic!("{name} must exist on notification_deliveries"));
        assert_eq!(column.1, data_type, "{name} must have the design type");
        assert_eq!(column.2, "YES", "{name} must be nullable");
    }

    let defaults: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT column_name, column_default
         FROM information_schema.columns
         WHERE table_schema = 'public'
           AND table_name = 'notification_deliveries'
           AND column_name IN ('digest_items', 'digest_hash')
         ORDER BY column_name",
    )
    .fetch_all(&db.pool)
    .await
    .expect("column defaults");
    assert_eq!(
        defaults,
        vec![
            ("digest_hash".to_owned(), None),
            ("digest_items".to_owned(), None),
        ],
        "the snapshot columns must have no default"
    );
}

/// 0027 применяется поверх базы с данными до 0026: уже доставленные сводка
/// и напоминание остаются без снимка и отпечатка.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn digest_snapshot_migration_keeps_existing_deliveries_without_snapshot() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0026-snapshot-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(26, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0026 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0026 should apply")
        .expect("migrations through 0026");

    let (household_id, owner_id, tasks_list_id) = create_household_before_events(&db.pool).await;
    let digest_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, created_at, updated_at
         )
         VALUES ($1, $2, $3, NULL, 'digest:2026-11-20', 'digest',
                 'sent', now(), now(), now())",
    )
    .bind(digest_id)
    .bind(household_id)
    .bind(owner_id)
    .execute(&db.pool)
    .await
    .expect("sent digest before the migration");
    let item_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version
         )
         VALUES ($1, $2, $3, 'Задача с уведомлением', 'open', 'normal', 'api', 0, 1)",
    )
    .bind(item_id)
    .bind(household_id)
    .bind(tasks_list_id)
    .execute(&db.pool)
    .await
    .expect("item before 0027");
    let reminder_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, '2026-11-20T09:00:00+00:00', 'reminder',
                 'sent', now(), now(), now())",
    )
    .bind(reminder_id)
    .bind(household_id)
    .bind(owner_id)
    .bind(item_id)
    .execute(&db.pool)
    .await
    .expect("sent reminder before the migration");

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0027 must apply over existing deliveries");

    for id in [digest_id, reminder_id] {
        let row: (Option<serde_json::Value>, Option<String>) = sqlx::query_as(
            "SELECT digest_items, digest_hash
             FROM notification_deliveries
             WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .expect("delivery after the migration");
        assert_eq!(
            row,
            (None, None),
            "a delivery sent before the migration must stay without a snapshot"
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

/// 0028: частичные индексы outbox / notification_deliveries и два новых
/// значения `audit_event_type` для аудита одноразовых ссылок консоли.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_debt_migration_adds_partial_indexes_and_audit_values() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    for (table, index_name, columns, predicate) in [
        (
            "outbox",
            "outbox_sent_at_idx",
            "(sent_at)",
            "status = 'sent'",
        ),
        (
            "notification_deliveries",
            "notification_deliveries_outbox_seq_idx",
            "(outbox_seq)",
            "outbox_seq IS NOT NULL",
        ),
        (
            "outbox",
            "outbox_chat_message_idx",
            "(chat_id, message_id)",
            "message_id IS NOT NULL",
        ),
    ] {
        let indexdef: Option<String> = sqlx::query_scalar(
            "SELECT indexdef FROM pg_indexes
             WHERE schemaname = 'public' AND tablename = $1 AND indexname = $2",
        )
        .bind(table)
        .bind(index_name)
        .fetch_optional(&db.pool)
        .await
        .unwrap_or_else(|error| panic!("lookup for {index_name} failed: {error}"));
        let indexdef =
            indexdef.unwrap_or_else(|| panic!("0028 must create {index_name} on {table}"));
        assert!(
            indexdef.contains(columns)
                && indexdef.contains("WHERE")
                && indexdef.contains(predicate),
            "{index_name} must index {columns} with WHERE {predicate}: {indexdef}"
        );
    }

    let values: Vec<String> =
        sqlx::query_scalar("SELECT unnest(enum_range(NULL::audit_event_type))::text")
            .fetch_all(&db.pool)
            .await
            .expect("audit_event_type values");
    for expected in ["owner_claim_issued", "admin_telegram_link_issued"] {
        assert!(
            values.iter().any(|value| value == expected),
            "audit_event_type must contain {expected}: {values:?}"
        );
    }
}

/// 0028 применяется поверх базы с данными до 0027: существующие строки
/// `outbox` и `notification_deliveries` сохраняются без изменений.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_debt_migration_applies_over_existing_outbox_and_deliveries() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0027-backend-debt-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(27, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0027 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0027 should apply")
        .expect("migrations through 0027");

    let (household_id, owner_id, tasks_list_id) = create_household_before_events(&db.pool).await;
    let sent_seq: i64 = sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload, status, message_id, sent_at)
         VALUES (1001, 'message', '{\"text\":\"hello\"}'::jsonb, 'sent', 42, now())
         RETURNING seq",
    )
    .fetch_one(&db.pool)
    .await
    .expect("sent outbox row before 0028");
    let pending_seq: i64 = sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload, status)
         VALUES (1002, 'message', '{\"text\":\"queued\"}'::jsonb, 'pending')
         RETURNING seq",
    )
    .fetch_one(&db.pool)
    .await
    .expect("pending outbox row before 0028");

    let item_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version
         )
         VALUES ($1, $2, $3, 'Задача до 0028', 'open', 'normal', 'api', 0, 1)",
    )
    .bind(item_id)
    .bind(household_id)
    .bind(tasks_list_id)
    .execute(&db.pool)
    .await
    .expect("item before 0028");

    let linked_delivery_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, outbox_seq, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, '2026-11-20T09:00:00+00:00', 'reminder',
                 'sent', now(), $5, now(), now())",
    )
    .bind(linked_delivery_id)
    .bind(household_id)
    .bind(owner_id)
    .bind(item_id)
    .bind(sent_seq)
    .execute(&db.pool)
    .await
    .expect("linked delivery before 0028");

    let unlinked_delivery_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, outbox_seq, created_at, updated_at
         )
         VALUES ($1, $2, $3, NULL, 'digest:2026-11-20', 'digest',
                 'pending', now(), NULL, now(), now())",
    )
    .bind(unlinked_delivery_id)
    .bind(household_id)
    .bind(owner_id)
    .execute(&db.pool)
    .await
    .expect("unlinked delivery before 0028");

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0028 must apply over existing outbox and notification_deliveries");

    let applied: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 28 AND success)",
    )
    .fetch_one(&db.pool)
    .await
    .expect("0028 migration record lookup");
    assert!(applied, "0028 must be recorded in _sqlx_migrations");

    let outbox_rows: Vec<(i64, i64, String, Option<i64>, bool)> = sqlx::query_as(
        "SELECT seq, chat_id, status::text, message_id, sent_at IS NOT NULL
         FROM outbox
         WHERE seq IN ($1, $2)
         ORDER BY seq",
    )
    .bind(sent_seq)
    .bind(pending_seq)
    .fetch_all(&db.pool)
    .await
    .expect("outbox rows after 0028");
    assert_eq!(
        outbox_rows,
        vec![
            (sent_seq, 1001, "sent".to_owned(), Some(42), true),
            (pending_seq, 1002, "pending".to_owned(), None, false),
        ],
        "existing outbox rows must stay intact after 0028"
    );

    let delivery_rows: Vec<(Uuid, String, Option<i64>)> = sqlx::query_as(
        "SELECT id, status::text, outbox_seq
         FROM notification_deliveries
         WHERE id IN ($1, $2)
         ORDER BY occurrence_key",
    )
    .bind(linked_delivery_id)
    .bind(unlinked_delivery_id)
    .fetch_all(&db.pool)
    .await
    .expect("delivery rows after 0028");
    assert_eq!(
        delivery_rows,
        vec![
            (linked_delivery_id, "sent".to_owned(), Some(sent_seq)),
            (unlinked_delivery_id, "pending".to_owned(), None),
        ],
        "existing notification_deliveries rows must stay intact after 0028"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// 0029: на чистой базе `closed_reason` принимает NULL, `completed`, `assigned`
/// и новое значение `unassigned`, а недопустимое значение отклоняется CHECK.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notice_unassigned_migration_allows_unassigned_and_rejects_invalid_reason() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let (household_id, owner_id, tasks_list_id) = create_household_before_events(&db.pool).await;
    let item_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version
         )
         VALUES ($1, $2, $3, 'Задача с назначением', 'open', 'normal', 'api', 0, 1)",
    )
    .bind(item_id)
    .bind(household_id)
    .bind(tasks_list_id)
    .execute(&db.pool)
    .await
    .expect("item on clean database");

    let delivery_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, 'assign:clean', 'assignment',
                 'sent', now(), now(), now())",
    )
    .bind(delivery_id)
    .bind(household_id)
    .bind(owner_id)
    .bind(item_id)
    .execute(&db.pool)
    .await
    .expect("assignment delivery with NULL closed_reason");

    for reason in [
        None,
        Some("completed"),
        Some("assigned"),
        Some("unassigned"),
    ] {
        sqlx::query(
            "UPDATE notification_deliveries
             SET closed_at = CASE WHEN $2 IS NULL THEN NULL ELSE now() END,
                 closed_reason = $2
             WHERE id = $1",
        )
        .bind(delivery_id)
        .bind(reason)
        .execute(&db.pool)
        .await
        .unwrap_or_else(|error| panic!("closed_reason = {reason:?} must be accepted: {error}"));
    }

    let stored: Option<String> =
        sqlx::query_scalar("SELECT closed_reason FROM notification_deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_one(&db.pool)
            .await
            .expect("closed_reason after unassigned update");
    assert_eq!(stored.as_deref(), Some("unassigned"));

    let invalid =
        sqlx::query("UPDATE notification_deliveries SET closed_reason = 'invalid' WHERE id = $1")
            .bind(delivery_id)
            .execute(&db.pool)
            .await;
    assert_check_violation(&invalid, "notification_deliveries_closed_reason");
}

/// 0029 применяется поверх схемы до 0028 с существующими доставками
/// (`closed_reason` = NULL / `completed` / `assigned`): старые строки
/// сохраняются без изменений, после миграции принимается `unassigned`,
/// а недопустимое значение отклоняется CHECK.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notice_unassigned_migration_applies_over_existing_deliveries() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0028-unassigned-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(28, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0028 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0028 should apply")
        .expect("migrations through 0028");

    let (household_id, owner_id, tasks_list_id) = create_household_before_events(&db.pool).await;
    let item_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version
         )
         VALUES ($1, $2, $3, 'Задача до 0029', 'open', 'normal', 'api', 0, 1)",
    )
    .bind(item_id)
    .bind(household_id)
    .bind(tasks_list_id)
    .execute(&db.pool)
    .await
    .expect("item before 0029");

    let open_id = Uuid::now_v7();
    let completed_id = Uuid::now_v7();
    let assigned_id = Uuid::now_v7();
    for (id, key, reason) in [
        (open_id, "01-open", None),
        (completed_id, "02-completed", Some("completed")),
        (assigned_id, "03-assigned", Some("assigned")),
    ] {
        sqlx::query(
            "INSERT INTO notification_deliveries (
                 id, household_id, user_id, item_id, occurrence_key, kind,
                 status, scheduled_at, closed_at, closed_reason, created_at, updated_at
             )
             VALUES (
                 $1, $2, $3, $4, $5, 'assignment', 'sent', now(),
                 CASE WHEN $6 IS NULL THEN NULL ELSE now() END,
                 $6, now(), now()
             )",
        )
        .bind(id)
        .bind(household_id)
        .bind(owner_id)
        .bind(item_id)
        .bind(key)
        .bind(reason)
        .execute(&db.pool)
        .await
        .unwrap_or_else(|error| panic!("delivery {key} before 0029 failed: {error}"));
    }

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0029 must apply over existing deliveries");

    let applied: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 29 AND success)",
    )
    .fetch_one(&db.pool)
    .await
    .expect("0029 migration record lookup");
    assert!(applied, "0029 must be recorded in _sqlx_migrations");

    let existing: Vec<(Uuid, Option<String>, bool)> = sqlx::query_as(
        "SELECT id, closed_reason, closed_at IS NOT NULL
         FROM notification_deliveries
         WHERE id IN ($1, $2, $3)
         ORDER BY occurrence_key",
    )
    .bind(open_id)
    .bind(completed_id)
    .bind(assigned_id)
    .fetch_all(&db.pool)
    .await
    .expect("existing deliveries after 0029");
    assert_eq!(
        existing,
        vec![
            (open_id, None, false),
            (completed_id, Some("completed".to_owned()), true),
            (assigned_id, Some("assigned".to_owned()), true),
        ],
        "existing deliveries must keep their closed_reason and closed_at after 0029"
    );

    let unassigned_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, closed_at, closed_reason, created_at, updated_at
         )
         VALUES (
             $1, $2, $3, $4, '04-unassigned', 'assignment',
             'sent', now(), now(), 'unassigned', now(), now()
         )",
    )
    .bind(unassigned_id)
    .bind(household_id)
    .bind(owner_id)
    .bind(item_id)
    .execute(&db.pool)
    .await
    .expect("unassigned closed_reason must be accepted after 0029");

    let unknown = sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, closed_at, closed_reason, created_at, updated_at
         )
         VALUES (
             $1, $2, $3, $4, '05-unknown', 'assignment',
             'sent', now(), now(), 'unknown', now(), now()
         )",
    )
    .bind(Uuid::now_v7())
    .bind(household_id)
    .bind(owner_id)
    .bind(item_id)
    .execute(&db.pool)
    .await;
    assert_check_violation(&unknown, "notification_deliveries_closed_reason");

    std::fs::remove_dir_all(&dir).ok();
}

async fn insert_saved_view(
    pool: &sqlx::PgPool,
    household_id: Uuid,
    scope: &str,
    owner_user_id: Option<Uuid>,
    name: &str,
    filter_json: serde_json::Value,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO saved_views (id, household_id, scope, owner_user_id, name, filter_json)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(id)
    .bind(household_id)
    .bind(scope)
    .bind(owner_user_id)
    .bind(name)
    .bind(filter_json)
    .execute(pool)
    .await?;
    Ok(id)
}

/// 0030: схема `saved_views`, три индекса, все CHECK/FK/UNIQUE-ограничения и
/// каскадное удаление при физическом удалении пользователя и household.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_views_migration_creates_schema_indexes_and_enforces_constraints() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let columns = table_shape(&db.pool, "saved_views").await;
    let shape: Vec<(&str, &str, &str)> = columns
        .iter()
        .map(|(name, data_type, nullable)| (name.as_str(), data_type.as_str(), nullable.as_str()))
        .collect();
    assert_eq!(
        shape,
        vec![
            ("id", "uuid", "NO"),
            ("household_id", "uuid", "NO"),
            ("scope", "text", "NO"),
            ("owner_user_id", "uuid", "YES"),
            ("name", "text", "NO"),
            ("filter_json", "jsonb", "NO"),
            ("created_at", "timestamp with time zone", "NO"),
            ("updated_at", "timestamp with time zone", "NO"),
        ],
        "saved_views must match the design schema"
    );

    let indexes: Vec<(String, String)> = sqlx::query_as(
        "SELECT indexname, indexdef
         FROM pg_indexes
         WHERE schemaname = 'public'
           AND tablename = 'saved_views'
           AND indexname IN (
               'saved_views_household_name_uq',
               'saved_views_personal_name_uq',
               'saved_views_household_scope_idx'
           )
         ORDER BY indexname",
    )
    .fetch_all(&db.pool)
    .await
    .expect("saved_views indexes");
    assert_eq!(
        indexes.len(),
        3,
        "0030 must create all three saved_views indexes: {indexes:?}"
    );
    let household_uq = indexes
        .iter()
        .find(|(name, _)| name == "saved_views_household_name_uq")
        .expect("saved_views_household_name_uq must exist");
    assert!(
        household_uq.1.contains("UNIQUE INDEX")
            && household_uq.1.contains("household_id, lower(name)")
            && household_uq.1.contains("WHERE (scope = 'household'::text)"),
        "unexpected saved_views_household_name_uq definition: {}",
        household_uq.1
    );
    let personal_uq = indexes
        .iter()
        .find(|(name, _)| name == "saved_views_personal_name_uq")
        .expect("saved_views_personal_name_uq must exist");
    assert!(
        personal_uq.1.contains("UNIQUE INDEX")
            && personal_uq
                .1
                .contains("household_id, owner_user_id, lower(name)")
            && personal_uq.1.contains("WHERE (scope = 'personal'::text)"),
        "unexpected saved_views_personal_name_uq definition: {}",
        personal_uq.1
    );
    let scope_idx = indexes
        .iter()
        .find(|(name, _)| name == "saved_views_household_scope_idx")
        .expect("saved_views_household_scope_idx must exist");
    assert!(
        scope_idx
            .1
            .contains("(household_id, scope, owner_user_id, created_at, id)"),
        "unexpected saved_views_household_scope_idx definition: {}",
        scope_idx.1
    );

    let household_a = support::create_household(&db.pool).await;
    let household_b = support::create_household(&db.pool).await;

    // Неизвестное значение scope отклоняется CHECK.
    let bad_scope = insert_saved_view(
        &db.pool,
        household_a.household_id,
        "global",
        None,
        "Общий",
        json!({}),
    )
    .await;
    assert_check_violation(&bad_scope, "saved_views_scope_check");

    // `saved_views_scope_owner_chk`: personal без owner_user_id и household с owner_user_id.
    let personal_without_owner = insert_saved_view(
        &db.pool,
        household_a.household_id,
        "personal",
        None,
        "Без владельца",
        json!({}),
    )
    .await;
    assert_check_violation(&personal_without_owner, "saved_views_scope_owner_chk");

    let household_with_owner = insert_saved_view(
        &db.pool,
        household_a.household_id,
        "household",
        Some(household_a.owner_id),
        "С владельцем",
        json!({}),
    )
    .await;
    assert_check_violation(&household_with_owner, "saved_views_scope_owner_chk");

    // `name` CHECK: пустое, пробельное и >64 символов отклоняются; ровно 64 — принимается.
    for bad_name in ["", "   ", &"а".repeat(65)] {
        let result = insert_saved_view(
            &db.pool,
            household_a.household_id,
            "household",
            None,
            bad_name,
            json!({}),
        )
        .await;
        assert_check_violation(&result, "saved_views_name_check");
    }
    let max_name_id = insert_saved_view(
        &db.pool,
        household_a.household_id,
        "household",
        None,
        &"а".repeat(64),
        json!({}),
    )
    .await
    .expect("64-char saved view name must be accepted");

    // `saved_views_owner_household_fk`: владелец из другого household отклоняется.
    let foreign_owner = insert_saved_view(
        &db.pool,
        household_a.household_id,
        "personal",
        Some(household_b.owner_id),
        "Чужой владелец",
        json!({}),
    )
    .await;
    assert_eq!(
        error_code(&foreign_owner).as_deref(),
        Some("23503"),
        "foreign owner_user_id must violate FK"
    );
    assert_eq!(
        error_constraint(&foreign_owner).as_deref(),
        Some("saved_views_owner_household_fk"),
        "FK violation must be saved_views_owner_household_fk"
    );

    // Уникальность по lower(name) внутри области и допустимость совпадений между областями/пользователями/household.
    let household_a_view = insert_saved_view(
        &db.pool,
        household_a.household_id,
        "household",
        None,
        "Дача",
        json!({"status": "open"}),
    )
    .await
    .expect("household view in household_a");

    let dup_household = insert_saved_view(
        &db.pool,
        household_a.household_id,
        "household",
        None,
        "дача",
        json!({}),
    )
    .await;
    assert_eq!(
        error_code(&dup_household).as_deref(),
        Some("23505"),
        "duplicate household view name must violate unique index"
    );
    assert_eq!(
        error_constraint(&dup_household).as_deref(),
        Some("saved_views_household_name_uq")
    );

    let owner_personal_view = insert_saved_view(
        &db.pool,
        household_a.household_id,
        "personal",
        Some(household_a.owner_id),
        "Дача",
        json!({"assignee": "mine"}),
    )
    .await
    .expect("same name in personal scope must be allowed");

    let dup_personal = insert_saved_view(
        &db.pool,
        household_a.household_id,
        "personal",
        Some(household_a.owner_id),
        "ДАЧА",
        json!({}),
    )
    .await;
    assert_eq!(
        error_code(&dup_personal).as_deref(),
        Some("23505"),
        "duplicate personal view name for same user must violate unique index"
    );
    assert_eq!(
        error_constraint(&dup_personal).as_deref(),
        Some("saved_views_personal_name_uq")
    );

    let member_personal_view = insert_saved_view(
        &db.pool,
        household_a.household_id,
        "personal",
        Some(household_a.member_id),
        "Дача",
        json!({}),
    )
    .await
    .expect("same personal view name for another user must be allowed");

    let household_b_view = insert_saved_view(
        &db.pool,
        household_b.household_id,
        "household",
        None,
        "Дача",
        json!({}),
    )
    .await
    .expect("same household view name in another household must be allowed");

    // Каскадное удаление при физическом удалении пользователя.
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(household_a.member_id)
        .execute(&db.pool)
        .await
        .expect("physical user deletion");
    let remaining_after_user_delete: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM saved_views WHERE id = ANY($1) ORDER BY id")
            .bind(vec![
                max_name_id,
                household_a_view,
                owner_personal_view,
                member_personal_view,
                household_b_view,
            ])
            .fetch_all(&db.pool)
            .await
            .expect("views after user delete");
    assert!(
        !remaining_after_user_delete.contains(&member_personal_view),
        "deleted user's personal view must cascade-delete"
    );
    assert!(
        remaining_after_user_delete.contains(&owner_personal_view)
            && remaining_after_user_delete.contains(&household_a_view)
            && remaining_after_user_delete.contains(&max_name_id)
            && remaining_after_user_delete.contains(&household_b_view),
        "other views must survive user deletion: {remaining_after_user_delete:?}"
    );

    // Каскадное удаление при физическом удалении household.
    sqlx::query("DELETE FROM households WHERE id = $1")
        .bind(household_a.household_id)
        .execute(&db.pool)
        .await
        .expect("physical household deletion");
    let remaining_after_household_delete: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM saved_views ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .expect("views after household delete");
    assert_eq!(
        remaining_after_household_delete,
        vec![household_b_view],
        "household deletion must cascade-delete all its saved_views and keep other households"
    );
}

/// 0030 применяется поверх схемы `0001..0029` с существующими данными, а
/// откат на `v0.3.2` (`0001..0029` + `set_ignore_missing(true)`) проходит без
/// ошибок и не ломает списки, задачи и поиск.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_views_migration_applies_over_0029_and_supports_rollback_to_v0_3_2() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0029-saved-views-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(29, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0029 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0029 should apply")
        .expect("migrations through 0029");

    // Существующие данные на схеме 0001..0029: household, участники, списки, задачи.
    let household = create_household_before_shopping_categories(&db.pool).await;
    let milk_id = insert_item_before_shopping_categories(
        &db.pool,
        household.household_id,
        household.tasks_list_id,
        household.owner_id,
        "Купить молоко",
        0,
    )
    .await;
    let flowers_id = insert_item_before_shopping_categories(
        &db.pool,
        household.household_id,
        household.tasks_list_id,
        household.member_id,
        "Полить цветы",
        1,
    )
    .await;

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0030 must apply over existing 0001..0029 schema and data");

    let applied_30: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 30 AND success)",
    )
    .fetch_one(&db.pool)
    .await
    .expect("0030 migration record lookup");
    assert!(applied_30, "0030 must be recorded in _sqlx_migrations");

    let household_view_id = insert_saved_view(
        &db.pool,
        household.household_id,
        "household",
        None,
        "Срочные",
        json!({"status": "open", "priorities": ["urgent", "high"]}),
    )
    .await
    .expect("household view after 0030");
    let personal_view_id = insert_saved_view(
        &db.pool,
        household.household_id,
        "personal",
        Some(household.owner_id),
        "Мои на сегодня",
        json!({"status": "open", "assignee": "mine", "due": "today"}),
    )
    .await
    .expect("personal view after 0030");

    // Имитация отката на v0.3.2: мигратор 0001..0029 с `set_ignore_missing(true)`.
    let mut rollback = Migrator::new(dir.as_path())
        .await
        .expect("v0.3.2 migrator through 0029 should resolve");
    rollback.set_ignore_missing(true);
    rollback
        .run(&db.pool)
        .await
        .expect("v0.3.2 migrator must succeed when 0030 is already applied");

    let saved_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM saved_views WHERE id IN ($1, $2)")
            .bind(household_view_id)
            .bind(personal_view_id)
            .fetch_one(&db.pool)
            .await
            .expect("saved_views rows must remain after rollback check");
    assert_eq!(saved_count, 2);

    // Существующие списки, задачи и поиск работают без ошибок.
    let mut conn = db.pool.acquire().await.expect("connection");
    let visible_lists = lists::list(&mut conn, household.household_id)
        .await
        .expect("lists::list must succeed after rollback");
    assert_eq!(visible_lists.len(), 3);

    let tasks = items::list_by_list(&mut conn, household.household_id, household.tasks_list_id)
        .await
        .expect("items::list_by_list must succeed after rollback");
    let task_ids: Vec<Uuid> = tasks.iter().map(|item| item.id).collect();
    assert!(
        task_ids.contains(&milk_id) && task_ids.contains(&flowers_id),
        "existing tasks must stay intact: {task_ids:?}"
    );

    let filters = SearchFilters {
        spec: FilterSpec {
            q: Some("молоко".into()),
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        chrono::Utc::now(),
        &filters,
    )
    .await
    .expect("items::search must succeed after rollback");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![milk_id],
        "search must keep returning existing items after rollback"
    );

    std::fs::remove_dir_all(&dir).ok();
}

async fn insert_bulk_operation(
    pool: &sqlx::PgPool,
    household_id: Uuid,
    actor_user_id: Option<Uuid>,
    actor_type: &str,
    operation: &str,
    entries: serde_json::Value,
    undone_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO bulk_operations (
             id, household_id, actor_user_id, actor_type, operation, entries, undone_at
         )
         VALUES ($1, $2, $3, $4::actor_type, $5, $6, $7)",
    )
    .bind(id)
    .bind(household_id)
    .bind(actor_user_id)
    .bind(actor_type)
    .bind(operation)
    .bind(entries)
    .bind(undone_at)
    .execute(pool)
    .await?;
    Ok(id)
}

/// 0031: схема `bulk_operations`, оба индекса, CHECK на 5 операций,
/// `ON DELETE SET NULL` при удалении пользователя и `ON DELETE CASCADE` при
/// удалении household.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_operations_migration_creates_schema_indexes_and_enforces_constraints() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let columns = table_shape(&db.pool, "bulk_operations").await;
    let shape: Vec<(&str, &str, &str)> = columns
        .iter()
        .map(|(name, data_type, nullable)| (name.as_str(), data_type.as_str(), nullable.as_str()))
        .collect();
    assert_eq!(
        shape,
        vec![
            ("id", "uuid", "NO"),
            ("household_id", "uuid", "NO"),
            ("actor_user_id", "uuid", "YES"),
            ("actor_type", "USER-DEFINED", "NO"),
            ("operation", "text", "NO"),
            ("entries", "jsonb", "NO"),
            ("created_at", "timestamp with time zone", "NO"),
            ("undone_at", "timestamp with time zone", "YES"),
        ],
        "bulk_operations must match the design schema"
    );

    let actor_type_udt: String = sqlx::query_scalar(
        "SELECT udt_name
         FROM information_schema.columns
         WHERE table_schema = 'public'
           AND table_name = 'bulk_operations'
           AND column_name = 'actor_type'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("actor_type udt_name");
    assert_eq!(actor_type_udt, "actor_type");

    let indexes: Vec<(String, String)> = sqlx::query_as(
        "SELECT indexname, indexdef
         FROM pg_indexes
         WHERE schemaname = 'public'
           AND tablename = 'bulk_operations'
           AND indexname IN (
               'bulk_operations_household_created_idx',
               'bulk_operations_created_at_idx'
           )
         ORDER BY indexname",
    )
    .fetch_all(&db.pool)
    .await
    .expect("bulk_operations indexes");
    assert_eq!(
        indexes.len(),
        2,
        "0031 must create both bulk_operations indexes: {indexes:?}"
    );
    let household_created_idx = indexes
        .iter()
        .find(|(name, _)| name == "bulk_operations_household_created_idx")
        .expect("bulk_operations_household_created_idx must exist");
    assert!(
        household_created_idx
            .1
            .contains("(household_id, created_at DESC)"),
        "unexpected bulk_operations_household_created_idx definition: {}",
        household_created_idx.1
    );
    let created_at_idx = indexes
        .iter()
        .find(|(name, _)| name == "bulk_operations_created_at_idx")
        .expect("bulk_operations_created_at_idx must exist");
    assert!(
        created_at_idx.1.contains("(created_at)"),
        "unexpected bulk_operations_created_at_idx definition: {}",
        created_at_idx.1
    );

    let household_a = support::create_household(&db.pool).await;
    let household_b = support::create_household(&db.pool).await;
    let now = chrono::Utc::now();

    // Все 5 допустимых операций с разными комбинациями actor_user_id и undone_at.
    let entries = json!([{"item_id": Uuid::now_v7(), "event_id": Uuid::now_v7()}]);
    let op_reschedule = insert_bulk_operation(
        &db.pool,
        household_a.household_id,
        Some(household_a.owner_id),
        "user",
        "reschedule",
        entries.clone(),
        None,
    )
    .await
    .expect("reschedule operation must be accepted");

    let op_move_list = insert_bulk_operation(
        &db.pool,
        household_a.household_id,
        Some(household_a.member_id),
        "user",
        "move_list",
        entries.clone(),
        Some(now),
    )
    .await
    .expect("move_list operation must be accepted");

    let op_assign = insert_bulk_operation(
        &db.pool,
        household_a.household_id,
        None,
        "home_assistant",
        "assign",
        entries.clone(),
        None,
    )
    .await
    .expect("assign operation with NULL actor_user_id must be accepted");

    let op_delete = insert_bulk_operation(
        &db.pool,
        household_a.household_id,
        Some(household_a.member_id),
        "user",
        "delete",
        entries.clone(),
        None,
    )
    .await
    .expect("delete operation must be accepted");

    let op_complete = insert_bulk_operation(
        &db.pool,
        household_b.household_id,
        None,
        "system",
        "complete",
        entries.clone(),
        Some(now),
    )
    .await
    .expect("complete operation in household_b must be accepted");

    // Недопустимое значение operation отклоняется CHECK.
    let bad_operation = insert_bulk_operation(
        &db.pool,
        household_a.household_id,
        Some(household_a.owner_id),
        "user",
        "archive",
        entries,
        None,
    )
    .await;
    assert_check_violation(&bad_operation, "bulk_operations_operation_check");

    // ON DELETE SET NULL при физическом удалении пользователя.
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(household_a.member_id)
        .execute(&db.pool)
        .await
        .expect("physical user deletion");

    let member_ops: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT id, actor_user_id
         FROM bulk_operations
         WHERE id IN ($1, $2)
         ORDER BY id",
    )
    .bind(op_move_list)
    .bind(op_delete)
    .fetch_all(&db.pool)
    .await
    .expect("bulk_operations rows after user delete");
    assert_eq!(
        member_ops.len(),
        2,
        "rows authored by deleted user must survive user deletion"
    );
    assert!(
        member_ops.iter().all(|(_, actor)| actor.is_none()),
        "actor_user_id must be set to NULL on user deletion: {member_ops:?}"
    );

    let owner_actor: Option<Uuid> =
        sqlx::query_scalar("SELECT actor_user_id FROM bulk_operations WHERE id = $1")
            .bind(op_reschedule)
            .fetch_one(&db.pool)
            .await
            .expect("owner operation after member delete");
    assert_eq!(owner_actor, Some(household_a.owner_id));

    // ON DELETE CASCADE при физическом удалении household.
    sqlx::query("DELETE FROM households WHERE id = $1")
        .bind(household_a.household_id)
        .execute(&db.pool)
        .await
        .expect("physical household deletion");

    let remaining: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM bulk_operations ORDER BY id")
        .fetch_all(&db.pool)
        .await
        .expect("bulk_operations rows after household delete");
    assert_eq!(
        remaining,
        vec![op_complete],
        "household deletion must cascade-delete its bulk_operations and keep other households"
    );
    let _ = op_assign;
}

/// 0031 применяется поверх схемы `0001..0030` с существующими данными (включая
/// `saved_views`), а имитация отката на `0001..0030` с `set_ignore_missing(true)`
/// проходит без ошибок и сохраняет данные и работоспособность списков, задач и поиска.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_operations_migration_applies_over_0030_and_supports_rollback() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0030-bulk-operations-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(30, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0030 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0030 should apply")
        .expect("migrations through 0030");

    // Существующие данные на схеме 0001..0030: household, задачи, сохранённый вид.
    let household = create_household_before_shopping_categories(&db.pool).await;
    let milk_id = insert_item_before_shopping_categories(
        &db.pool,
        household.household_id,
        household.tasks_list_id,
        household.owner_id,
        "Купить молоко",
        0,
    )
    .await;
    let flowers_id = insert_item_before_shopping_categories(
        &db.pool,
        household.household_id,
        household.tasks_list_id,
        household.member_id,
        "Полить цветы",
        1,
    )
    .await;
    let view_id = insert_saved_view(
        &db.pool,
        household.household_id,
        "household",
        None,
        "Открытые",
        json!({"status": "open"}),
    )
    .await
    .expect("saved view on 0001..0030");

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0031 must apply over existing 0001..0030 schema and data");

    let applied_31: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 31 AND success)",
    )
    .fetch_one(&db.pool)
    .await
    .expect("0031 migration record lookup");
    assert!(applied_31, "0031 must be recorded in _sqlx_migrations");

    let bulk_op_id = insert_bulk_operation(
        &db.pool,
        household.household_id,
        Some(household.owner_id),
        "user",
        "reschedule",
        json!([{"item_id": milk_id, "event_id": Uuid::now_v7()}]),
        None,
    )
    .await
    .expect("bulk operation row after 0031");

    // Имитация отката на схемы 0001..0030 с `set_ignore_missing(true)`.
    let mut rollback = Migrator::new(dir.as_path())
        .await
        .expect("migrator through 0030 should resolve");
    rollback.set_ignore_missing(true);
    rollback
        .run(&db.pool)
        .await
        .expect("0001..0030 migrator must succeed when 0031 is already applied");

    let bulk_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM bulk_operations WHERE id = $1)")
            .bind(bulk_op_id)
            .fetch_one(&db.pool)
            .await
            .expect("bulk_operations row must remain after rollback check");
    assert!(bulk_exists);

    let view_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM saved_views WHERE id = $1)")
            .bind(view_id)
            .fetch_one(&db.pool)
            .await
            .expect("saved_views row must remain after rollback check");
    assert!(view_exists);

    // Существующие списки, задачи и поиск работают без ошибок.
    let mut conn = db.pool.acquire().await.expect("connection");
    let visible_lists = lists::list(&mut conn, household.household_id)
        .await
        .expect("lists::list must succeed after rollback");
    assert_eq!(visible_lists.len(), 3);

    let tasks = items::list_by_list(&mut conn, household.household_id, household.tasks_list_id)
        .await
        .expect("items::list_by_list must succeed after rollback");
    let task_ids: Vec<Uuid> = tasks.iter().map(|item| item.id).collect();
    assert!(
        task_ids.contains(&milk_id) && task_ids.contains(&flowers_id),
        "existing tasks must stay intact: {task_ids:?}"
    );

    let filters = SearchFilters {
        spec: FilterSpec {
            q: Some("молоко".into()),
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        chrono::Utc::now(),
        &filters,
    )
    .await
    .expect("items::search must succeed after rollback");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![milk_id],
        "search must keep returning existing items after rollback"
    );

    std::fs::remove_dir_all(&dir).ok();
}

async fn insert_shopping_category(
    pool: &sqlx::PgPool,
    household_id: Uuid,
    name: &str,
    position: i32,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO shopping_categories (id, household_id, name, position)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(id)
    .bind(household_id)
    .bind(name)
    .bind(position)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn insert_shopping_store(
    pool: &sqlx::PgPool,
    household_id: Uuid,
    name: &str,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO shopping_stores (id, household_id, name)
         VALUES ($1, $2, $3)",
    )
    .bind(id)
    .bind(household_id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// 0032: схема таблиц `shopping_categories` (без `builtin_key`),
/// `shopping_stores`, `shopping_store_categories`, `shopping_category_memory`,
/// колонка `items.category_id`, индексы, CHECK/UNIQUE/составные FK и каскады.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_categories_migration_creates_schema_indexes_and_enforces_constraints() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    let categories_columns = table_shape(&db.pool, "shopping_categories").await;
    let categories_shape: Vec<(&str, &str, &str)> = categories_columns
        .iter()
        .map(|(name, data_type, nullable)| (name.as_str(), data_type.as_str(), nullable.as_str()))
        .collect();
    assert_eq!(
        categories_shape,
        vec![
            ("id", "uuid", "NO"),
            ("household_id", "uuid", "NO"),
            ("name", "text", "NO"),
            ("position", "integer", "NO"),
            ("created_at", "timestamp with time zone", "NO"),
            ("updated_at", "timestamp with time zone", "NO"),
        ],
        "shopping_categories must match the design schema without builtin_key"
    );

    let stores_columns = table_shape(&db.pool, "shopping_stores").await;
    let stores_shape: Vec<(&str, &str, &str)> = stores_columns
        .iter()
        .map(|(name, data_type, nullable)| (name.as_str(), data_type.as_str(), nullable.as_str()))
        .collect();
    assert_eq!(
        stores_shape,
        vec![
            ("id", "uuid", "NO"),
            ("household_id", "uuid", "NO"),
            ("name", "text", "NO"),
            ("created_at", "timestamp with time zone", "NO"),
            ("updated_at", "timestamp with time zone", "NO"),
        ],
        "shopping_stores must match the design schema"
    );

    let store_categories_columns = table_shape(&db.pool, "shopping_store_categories").await;
    let store_categories_shape: Vec<(&str, &str, &str)> = store_categories_columns
        .iter()
        .map(|(name, data_type, nullable)| (name.as_str(), data_type.as_str(), nullable.as_str()))
        .collect();
    assert_eq!(
        store_categories_shape,
        vec![
            ("store_id", "uuid", "NO"),
            ("category_id", "uuid", "NO"),
            ("household_id", "uuid", "NO"),
            ("position", "integer", "NO"),
        ],
        "shopping_store_categories must match the design schema"
    );

    let memory_columns = table_shape(&db.pool, "shopping_category_memory").await;
    let memory_shape: Vec<(&str, &str, &str)> = memory_columns
        .iter()
        .map(|(name, data_type, nullable)| (name.as_str(), data_type.as_str(), nullable.as_str()))
        .collect();
    assert_eq!(
        memory_shape,
        vec![
            ("household_id", "uuid", "NO"),
            ("normalized_title", "text", "NO"),
            ("category_id", "uuid", "NO"),
            ("updated_at", "timestamp with time zone", "NO"),
        ],
        "shopping_category_memory must match the design schema"
    );

    let items_category_col: Option<(String, String)> = sqlx::query_as(
        "SELECT data_type, is_nullable
         FROM information_schema.columns
         WHERE table_schema = 'public'
           AND table_name = 'items'
           AND column_name = 'category_id'",
    )
    .fetch_optional(&db.pool)
    .await
    .expect("items.category_id column lookup");
    assert_eq!(
        items_category_col,
        Some(("uuid".to_owned(), "YES".to_owned())),
        "items.category_id must be a nullable uuid column"
    );

    let indexes: Vec<(String, String)> = sqlx::query_as(
        "SELECT indexname, indexdef
         FROM pg_indexes
         WHERE schemaname = 'public'
           AND indexname IN (
               'shopping_categories_household_name_uq',
               'shopping_categories_household_pos_idx',
               'shopping_stores_household_name_uq',
               'shopping_store_categories_order_idx',
               'shopping_category_memory_updated_idx',
               'items_shopping_category_idx'
           )
         ORDER BY indexname",
    )
    .fetch_all(&db.pool)
    .await
    .expect("0032 indexes lookup");
    assert_eq!(
        indexes.len(),
        6,
        "0032 must create all 6 indexes: {indexes:?}"
    );
    let idx_def = |name: &str| -> &str {
        indexes
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, def)| def.as_str())
            .unwrap_or_else(|| panic!("index {name} must exist"))
    };
    assert!(
        idx_def("shopping_categories_household_name_uq").contains("UNIQUE INDEX")
            && idx_def("shopping_categories_household_name_uq")
                .contains("(household_id, lower(name))"),
        "unexpected shopping_categories_household_name_uq: {}",
        idx_def("shopping_categories_household_name_uq")
    );
    assert!(
        idx_def("shopping_categories_household_pos_idx")
            .contains("(household_id, \"position\", id)")
            || idx_def("shopping_categories_household_pos_idx")
                .contains("(household_id, position, id)"),
        "unexpected shopping_categories_household_pos_idx: {}",
        idx_def("shopping_categories_household_pos_idx")
    );
    assert!(
        idx_def("shopping_stores_household_name_uq").contains("UNIQUE INDEX")
            && idx_def("shopping_stores_household_name_uq").contains("(household_id, lower(name))"),
        "unexpected shopping_stores_household_name_uq: {}",
        idx_def("shopping_stores_household_name_uq")
    );
    assert!(
        idx_def("shopping_store_categories_order_idx")
            .contains("(store_id, \"position\", category_id)")
            || idx_def("shopping_store_categories_order_idx")
                .contains("(store_id, position, category_id)"),
        "unexpected shopping_store_categories_order_idx: {}",
        idx_def("shopping_store_categories_order_idx")
    );
    assert!(
        idx_def("shopping_category_memory_updated_idx")
            .contains("(household_id, updated_at, normalized_title)"),
        "unexpected shopping_category_memory_updated_idx: {}",
        idx_def("shopping_category_memory_updated_idx")
    );
    assert!(
        idx_def("items_shopping_category_idx").contains("(household_id, list_id, category_id)")
            && idx_def("items_shopping_category_idx").contains("WHERE (deleted_at IS NULL)"),
        "unexpected items_shopping_category_idx: {}",
        idx_def("items_shopping_category_idx")
    );

    let household_a = support::create_household(&db.pool).await;
    let household_b = support::create_household(&db.pool).await;

    // CHECK на name для shopping_categories и shopping_stores.
    for bad_name in ["", "   ", &"а".repeat(65)] {
        let cat_res =
            insert_shopping_category(&db.pool, household_a.household_id, bad_name, 0).await;
        assert_check_violation(&cat_res, "shopping_categories_name_check");

        let store_res = insert_shopping_store(&db.pool, household_a.household_id, bad_name).await;
        assert_check_violation(&store_res, "shopping_stores_name_check");
    }
    let _max_cat = insert_shopping_category(&db.pool, household_a.household_id, &"а".repeat(64), 0)
        .await
        .expect("64-char category name must be accepted");
    let _max_store = insert_shopping_store(&db.pool, household_a.household_id, &"а".repeat(64))
        .await
        .expect("64-char store name must be accepted");

    // Регистронезависимая уникальность lower(name) внутри household и допустимость в другом.
    let cat_a1 = insert_shopping_category(&db.pool, household_a.household_id, "Зоотовары", 1)
        .await
        .expect("category in household_a");
    let cat_a2 = insert_shopping_category(&db.pool, household_a.household_id, "Кофе и чай", 2)
        .await
        .expect("second category in household_a");
    let dup_cat =
        insert_shopping_category(&db.pool, household_a.household_id, "зоотовары", 3).await;
    assert_eq!(error_code(&dup_cat).as_deref(), Some("23505"));
    assert_eq!(
        error_constraint(&dup_cat).as_deref(),
        Some("shopping_categories_household_name_uq")
    );
    let cat_b = insert_shopping_category(&db.pool, household_b.household_id, "Зоотовары", 1)
        .await
        .expect("same category name in household_b must be allowed");

    let store_a1 = insert_shopping_store(&db.pool, household_a.household_id, "Пятёрочка")
        .await
        .expect("store in household_a");
    let store_a2 = insert_shopping_store(&db.pool, household_a.household_id, "Лента")
        .await
        .expect("second store in household_a");
    let dup_store = insert_shopping_store(&db.pool, household_a.household_id, "пятёрочка").await;
    assert_eq!(error_code(&dup_store).as_deref(), Some("23505"));
    assert_eq!(
        error_constraint(&dup_store).as_deref(),
        Some("shopping_stores_household_name_uq")
    );
    let store_b = insert_shopping_store(&db.pool, household_b.household_id, "Пятёрочка")
        .await
        .expect("same store name in household_b must be allowed");

    // CHECK на normalized_title для shopping_category_memory.
    for bad_title in ["", "   ", &"а".repeat(201)] {
        let mem_res = sqlx::query(
            "INSERT INTO shopping_category_memory (household_id, normalized_title, category_id)
             VALUES ($1, $2, $3)",
        )
        .bind(household_a.household_id)
        .bind(bad_title)
        .bind(cat_a1)
        .execute(&db.pool)
        .await;
        assert_check_violation(&mem_res, "shopping_category_memory_normalized_title_check");
    }
    sqlx::query(
        "INSERT INTO shopping_category_memory (household_id, normalized_title, category_id)
         VALUES ($1, $2, $3)",
    )
    .bind(household_a.household_id)
    .bind("а".repeat(200))
    .bind(cat_a2)
    .execute(&db.pool)
    .await
    .expect("200-char normalized_title must be accepted");

    // Запрет меж-household ссылок по составным FK.
    let item_a = support::create_item(
        &db.pool,
        &household_a,
        household_a.shopping_list_id,
        &household_a.owner(),
        support::new_item(household_a.shopping_list_id, "Корм для кота"),
    )
    .await;

    let cross_item_cat = sqlx::query("UPDATE items SET category_id = $1 WHERE id = $2")
        .bind(cat_b)
        .bind(item_a.id)
        .execute(&db.pool)
        .await;
    assert_eq!(error_code(&cross_item_cat).as_deref(), Some("23503"));
    assert_eq!(
        error_constraint(&cross_item_cat).as_deref(),
        Some("items_category_household_fk")
    );

    let cross_store_cat_foreign_cat = sqlx::query(
        "INSERT INTO shopping_store_categories (store_id, category_id, household_id, position)
         VALUES ($1, $2, $3, 0)",
    )
    .bind(store_a1)
    .bind(cat_b)
    .bind(household_a.household_id)
    .execute(&db.pool)
    .await;
    assert_eq!(
        error_code(&cross_store_cat_foreign_cat).as_deref(),
        Some("23503")
    );
    assert_eq!(
        error_constraint(&cross_store_cat_foreign_cat).as_deref(),
        Some("shopping_store_categories_category_fk")
    );

    let cross_store_cat_foreign_store = sqlx::query(
        "INSERT INTO shopping_store_categories (store_id, category_id, household_id, position)
         VALUES ($1, $2, $3, 0)",
    )
    .bind(store_b)
    .bind(cat_a1)
    .bind(household_a.household_id)
    .execute(&db.pool)
    .await;
    assert_eq!(
        error_code(&cross_store_cat_foreign_store).as_deref(),
        Some("23503")
    );
    assert_eq!(
        error_constraint(&cross_store_cat_foreign_store).as_deref(),
        Some("shopping_store_categories_store_fk")
    );

    let cross_memory_cat = sqlx::query(
        "INSERT INTO shopping_category_memory (household_id, normalized_title, category_id)
         VALUES ($1, 'корм для кота', $2)",
    )
    .bind(household_a.household_id)
    .bind(cat_b)
    .execute(&db.pool)
    .await;
    assert_eq!(error_code(&cross_memory_cat).as_deref(), Some("23503"));
    assert_eq!(
        error_constraint(&cross_memory_cat).as_deref(),
        Some("shopping_category_memory_cat_fk")
    );

    // Заполняем валидные связи для проверки каскадов.
    sqlx::query("UPDATE items SET category_id = $1 WHERE id = $2")
        .bind(cat_a1)
        .bind(item_a.id)
        .execute(&db.pool)
        .await
        .expect("assign same-household category to item");
    for (store_id, cat_id, pos) in [
        (store_a1, cat_a1, 0),
        (store_a1, cat_a2, 1),
        (store_a2, cat_a2, 0),
    ] {
        sqlx::query(
            "INSERT INTO shopping_store_categories (store_id, category_id, household_id, position)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(store_id)
        .bind(cat_id)
        .bind(household_a.household_id)
        .bind(pos)
        .execute(&db.pool)
        .await
        .expect("store category order in household_a");
    }
    sqlx::query(
        "INSERT INTO shopping_store_categories (store_id, category_id, household_id, position)
         VALUES ($1, $2, $3, 0)",
    )
    .bind(store_b)
    .bind(cat_b)
    .bind(household_b.household_id)
    .execute(&db.pool)
    .await
    .expect("store category order in household_b");

    sqlx::query(
        "INSERT INTO shopping_category_memory (household_id, normalized_title, category_id)
         VALUES ($1, 'корм для кота', $2), ($3, 'корм для кота', $4)",
    )
    .bind(household_a.household_id)
    .bind(cat_a1)
    .bind(household_b.household_id)
    .bind(cat_b)
    .execute(&db.pool)
    .await
    .expect("memory entries in both households");

    // 1. Удаление категории `cat_a1`:
    //    - обнуляет только `items.category_id`, сохраняя `items.household_id` и саму строку;
    //    - каскадно удаляет строки `shopping_store_categories` и `shopping_category_memory`.
    sqlx::query("DELETE FROM shopping_categories WHERE id = $1")
        .bind(cat_a1)
        .execute(&db.pool)
        .await
        .expect("delete category cat_a1");

    let item_after_cat_delete: (Uuid, Option<Uuid>) =
        sqlx::query_as("SELECT household_id, category_id FROM items WHERE id = $1")
            .bind(item_a.id)
            .fetch_one(&db.pool)
            .await
            .expect("item must survive category deletion");
    assert_eq!(
        item_after_cat_delete,
        (household_a.household_id, None),
        "deleting a category must set only items.category_id to NULL and keep household_id"
    );

    let sc_for_cat_a1: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shopping_store_categories WHERE category_id = $1")
            .bind(cat_a1)
            .fetch_one(&db.pool)
            .await
            .expect("store categories count for deleted category");
    assert_eq!(sc_for_cat_a1, 0);

    let mem_for_cat_a1: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shopping_category_memory WHERE category_id = $1")
            .bind(cat_a1)
            .fetch_one(&db.pool)
            .await
            .expect("memory count for deleted category");
    assert_eq!(mem_for_cat_a1, 0);

    // 2. Удаление магазина `store_a1`: каскадно удаляет его `shopping_store_categories`,
    //    не трогая `store_a2` и `shopping_categories`.
    sqlx::query("DELETE FROM shopping_stores WHERE id = $1")
        .bind(store_a1)
        .execute(&db.pool)
        .await
        .expect("delete store_a1");

    let sc_for_store_a1: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shopping_store_categories WHERE store_id = $1")
            .bind(store_a1)
            .fetch_one(&db.pool)
            .await
            .expect("store categories count for deleted store");
    assert_eq!(sc_for_store_a1, 0);

    let sc_for_store_a2: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shopping_store_categories WHERE store_id = $1")
            .bind(store_a2)
            .fetch_one(&db.pool)
            .await
            .expect("store categories count for remaining store");
    assert_eq!(sc_for_store_a2, 1);

    // 3. Удаление `household_a`: привязываем `item_a` к оставшейся `cat_a2`,
    //    чтобы одновременно проверить `ON DELETE CASCADE` (households -> items,
    //    shopping_categories) и `ON DELETE SET NULL (category_id)` без конфликта,
    //    и убеждаемся, что данные `household_a` удалены, а `household_b` сохранены.
    sqlx::query("UPDATE items SET category_id = $1 WHERE id = $2")
        .bind(cat_a2)
        .bind(item_a.id)
        .execute(&db.pool)
        .await
        .expect("assign remaining category cat_a2 to item_a before household delete");

    sqlx::query("DELETE FROM households WHERE id = $1")
        .bind(household_a.household_id)
        .execute(&db.pool)
        .await
        .expect("delete household_a");

    let household_a_cats: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shopping_categories WHERE household_id = $1")
            .bind(household_a.household_id)
            .fetch_one(&db.pool)
            .await
            .expect("household_a categories after household delete");
    assert_eq!(household_a_cats, 0);

    let household_b_cats: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM shopping_categories WHERE household_id = $1 ORDER BY id",
    )
    .bind(household_b.household_id)
    .fetch_all(&db.pool)
    .await
    .expect("household_b categories after household_a delete");
    assert!(
        household_b_cats.contains(&cat_b),
        "household_b category must survive household_a deletion: {household_b_cats:?}"
    );

    let item_a_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM items WHERE id = $1)")
            .bind(item_a.id)
            .fetch_one(&db.pool)
            .await
            .expect("item_a existence after household delete");
    assert!(!item_a_exists);

    let remaining_stores: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM shopping_stores ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .expect("remaining stores");
    assert_eq!(remaining_stores, vec![store_b]);

    let remaining_store_cats: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT store_id, category_id FROM shopping_store_categories")
            .fetch_all(&db.pool)
            .await
            .expect("remaining store categories");
    assert_eq!(remaining_store_cats, vec![(store_b, cat_b)]);

    let remaining_memory: Vec<(Uuid, String, Uuid)> = sqlx::query_as(
        "SELECT household_id, normalized_title, category_id FROM shopping_category_memory",
    )
    .fetch_all(&db.pool)
    .await
    .expect("remaining memory");
    assert_eq!(
        remaining_memory,
        vec![(household_b.household_id, "корм для кота".to_owned(), cat_b)]
    );
}

/// 0032 применяется поверх схемы `0001..0031` с активным и мягко удалённым
/// household: активный получает 11 стартовых отделов (`position = 0..10`),
/// мягко удалённый — 0; бэкфил идемпотентен; откат на `0001..0031` с
/// `set_ignore_missing(true)` проходит без ошибок и сохраняет работоспособность
/// списков, элементов и поиска.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_categories_migration_backfills_over_0031_and_supports_rollback() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0031-shopping-categories-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(31, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0031 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0031 should apply")
        .expect("migrations through 0031");

    // Активный household и его существующие элементы на схеме 0001..0031
    // создаются прямым SQL (без репозиторных хелперов, которые опираются на 0032+).
    let active_household_id = Uuid::now_v7();
    let owner_id = Uuid::now_v7();
    let member_id = Uuid::now_v7();
    let tasks_list_id = Uuid::now_v7();
    let shopping_list_id = Uuid::now_v7();
    let events_list_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO households (id, name, timezone)
         VALUES ($1, 'Активный household', 'Europe/Moscow')",
    )
    .bind(active_household_id)
    .execute(&db.pool)
    .await
    .expect("active household on 0001..0031");
    for (user_id, tg_id, name, role) in [
        (owner_id, 6_600_000_001_i64, "Владелец", "owner"),
        (member_id, 6_600_000_002_i64, "Участник", "member"),
    ] {
        sqlx::query(
            "INSERT INTO users (
                 id, household_id, telegram_user_id, telegram_chat_id, display_name,
                 role, settings
             )
             VALUES ($1, $2, $3, $3, $4, $5::user_role, '{}'::jsonb)",
        )
        .bind(user_id)
        .bind(active_household_id)
        .bind(tg_id)
        .bind(name)
        .bind(role)
        .execute(&db.pool)
        .await
        .expect("user on 0001..0031");
    }
    for (list_id, kind, name, position) in [
        (tasks_list_id, "tasks", "Задачи", 0),
        (shopping_list_id, "shopping", "Покупки", 1),
        (events_list_id, "events", "Календарь", 2),
    ] {
        sqlx::query(
            "INSERT INTO lists (
                 id, household_id, kind, name, is_default, is_archived, position
             )
             VALUES ($1, $2, $3::list_kind, $4, true, false, $5)",
        )
        .bind(list_id)
        .bind(active_household_id)
        .bind(kind)
        .bind(name)
        .bind(position)
        .execute(&db.pool)
        .await
        .expect("list on 0001..0031");
    }
    let milk_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source,
             created_by_user_id, position, version
         )
         VALUES ($1, $2, $3, 'Купить молоко', 'open', 'normal', 'telegram', $4, 0, 1)",
    )
    .bind(milk_id)
    .bind(active_household_id)
    .bind(shopping_list_id)
    .bind(owner_id)
    .execute(&db.pool)
    .await
    .expect("shopping item on 0001..0031");
    let flowers_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source,
             created_by_user_id, position, version
         )
         VALUES ($1, $2, $3, 'Полить цветы', 'open', 'normal', 'telegram', $4, 0, 1)",
    )
    .bind(flowers_id)
    .bind(active_household_id)
    .bind(tasks_list_id)
    .bind(member_id)
    .execute(&db.pool)
    .await
    .expect("task item on 0001..0031");

    // Мягко удалённый household (deleted_at IS NOT NULL) не должен получать бэкфил.
    let deleted_household_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO households (id, name, timezone, deleted_at)
         VALUES ($1, 'Удалённый household', 'Europe/Moscow', now())",
    )
    .bind(deleted_household_id)
    .execute(&db.pool)
    .await
    .expect("soft-deleted household on 0001..0031");

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0032 must apply over existing 0001..0031 schema and data");

    let applied_32: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 32 AND success)",
    )
    .fetch_one(&db.pool)
    .await
    .expect("0032 migration record lookup");
    assert!(applied_32, "0032 must be recorded in _sqlx_migrations");

    let active_categories: Vec<(String, i32)> = sqlx::query_as(
        "SELECT name, position
         FROM shopping_categories
         WHERE household_id = $1
         ORDER BY position, id",
    )
    .bind(active_household_id)
    .fetch_all(&db.pool)
    .await
    .expect("backfilled categories for active household");
    let expected_categories: Vec<(String, i32)> =
        tasklerq::domain::shopping::DEFAULT_SHOPPING_CATEGORIES
            .iter()
            .enumerate()
            .map(|(idx, name)| ((*name).to_owned(), i32::try_from(idx).expect("fits i32")))
            .collect();
    assert_eq!(
        active_categories, expected_categories,
        "active household must receive the exact 11 starter categories at positions 0..10"
    );

    let deleted_categories_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shopping_categories WHERE household_id = $1")
            .bind(deleted_household_id)
            .fetch_one(&db.pool)
            .await
            .expect("categories count for soft-deleted household");
    assert_eq!(
        deleted_categories_count, 0,
        "soft-deleted household must not receive backfilled categories"
    );

    // Повторное выполнение INSERT бэкфила из 0032 должно быть идемпотентным (ON CONFLICT DO NOTHING)
    // и использовать gen_random_uuid() (без uuidv7() ради PG 15–17).
    let migration_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations/0032_shopping_categories.sql");
    let migration_sql =
        std::fs::read_to_string(&migration_path).expect("0032_shopping_categories.sql must exist");
    let executable_sql: String = migration_sql
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !executable_sql.to_ascii_lowercase().contains("uuidv7("),
        "0032 must not call uuidv7() to stay compatible with PostgreSQL 15-17"
    );
    assert!(
        executable_sql.contains("gen_random_uuid()"),
        "0032 backfill must use gen_random_uuid()"
    );
    let backfill_tail = migration_sql
        .split_once("INSERT INTO shopping_categories")
        .expect("0032 must contain the shopping_categories backfill")
        .1
        .trim()
        .trim_end_matches(';');
    sqlx::query(&format!("INSERT INTO shopping_categories {backfill_tail}"))
        .execute(&db.pool)
        .await
        .expect("backfill INSERT must be idempotent");
    let count_after_repeat: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shopping_categories WHERE household_id = $1")
            .bind(active_household_id)
            .fetch_one(&db.pool)
            .await
            .expect("category count after repeat backfill");
    assert_eq!(count_after_repeat, 11);

    // Проверяем, что существующие элементы имеют NULL в category_id.
    let milk_cat: Option<Uuid> = sqlx::query_scalar("SELECT category_id FROM items WHERE id = $1")
        .bind(milk_id)
        .fetch_one(&db.pool)
        .await
        .expect("existing item category_id");
    assert_eq!(milk_cat, None);

    // Создаём данные в новых таблицах после 0032.
    let dairy_cat_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM shopping_categories
         WHERE household_id = $1 AND name = 'Молочное и яйца'",
    )
    .bind(active_household_id)
    .fetch_one(&db.pool)
    .await
    .expect("dairy category id");

    sqlx::query("UPDATE items SET category_id = $1 WHERE id = $2")
        .bind(dairy_cat_id)
        .bind(milk_id)
        .execute(&db.pool)
        .await
        .expect("assign category to milk");

    let store_id = insert_shopping_store(&db.pool, active_household_id, "ВкусВилл")
        .await
        .expect("store after 0032");
    sqlx::query(
        "INSERT INTO shopping_store_categories (store_id, category_id, household_id, position)
         VALUES ($1, $2, $3, 0)",
    )
    .bind(store_id)
    .bind(dairy_cat_id)
    .bind(active_household_id)
    .execute(&db.pool)
    .await
    .expect("store category after 0032");
    sqlx::query(
        "INSERT INTO shopping_category_memory (household_id, normalized_title, category_id)
         VALUES ($1, 'купить молоко', $2)",
    )
    .bind(active_household_id)
    .bind(dairy_cat_id)
    .execute(&db.pool)
    .await
    .expect("category memory after 0032");

    // Имитация отката на схемы 0001..0031 с `set_ignore_missing(true)`.
    let mut rollback = Migrator::new(dir.as_path())
        .await
        .expect("migrator through 0031 should resolve");
    rollback.set_ignore_missing(true);
    rollback
        .run(&db.pool)
        .await
        .expect("0001..0031 migrator must succeed when 0032 is already applied");

    let preserved_counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
             (SELECT count(*) FROM shopping_categories WHERE household_id = $1),
             (SELECT count(*) FROM shopping_stores WHERE id = $2),
             (SELECT count(*) FROM shopping_store_categories WHERE store_id = $2),
             (SELECT count(*) FROM shopping_category_memory WHERE household_id = $1)",
    )
    .bind(active_household_id)
    .bind(store_id)
    .fetch_one(&db.pool)
    .await
    .expect("new table rows must remain after rollback check");
    assert_eq!(preserved_counts, (11, 1, 1, 1));

    // Существующие списки, элементы и поиск продолжают работать без ошибок.
    let mut conn = db.pool.acquire().await.expect("connection");
    let visible_lists = lists::list(&mut conn, active_household_id)
        .await
        .expect("lists::list must succeed after rollback");
    assert_eq!(visible_lists.len(), 3);

    let shopping_items = items::list_by_list(&mut conn, active_household_id, shopping_list_id)
        .await
        .expect("items::list_by_list for shopping must succeed after rollback");
    assert_eq!(
        shopping_items.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![milk_id]
    );

    let task_items = items::list_by_list(&mut conn, active_household_id, tasks_list_id)
        .await
        .expect("items::list_by_list for tasks must succeed after rollback");
    assert_eq!(
        task_items.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![flowers_id]
    );

    let filters = SearchFilters {
        spec: FilterSpec {
            q: Some("молоко".into()),
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        active_household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        chrono::Utc::now(),
        &filters,
    )
    .await
    .expect("items::search must succeed after rollback");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![milk_id],
        "search must keep returning existing items after rollback"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// 0033: nullable-колонки `items.{reminder_mode, reminder_offsets, remind_at}`,
/// CHECK-ограничения (`items_reminder_mode_check`, `items_reminder_offsets_chk`,
/// `items_reminder_mute_remind_at_chk`), частичный индекс `idx_items_remind_at_open`
/// и `notification_deliveries.digest_view_id` без FK на `saved_views`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flexible_reminders_migration_creates_columns_index_and_enforces_constraints() {
    let db = support::empty_db().await;
    migrations::run(&db.pool)
        .await
        .expect("migrations should apply on a clean database");

    // Проверяем определения новых колонок в `items` и `notification_deliveries`.
    let item_cols: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT column_name, data_type, udt_name, is_nullable
         FROM information_schema.columns
         WHERE table_schema = 'public'
           AND table_name = 'items'
           AND column_name IN ('reminder_mode', 'reminder_offsets', 'remind_at')
         ORDER BY column_name",
    )
    .fetch_all(&db.pool)
    .await
    .expect("items reminder columns lookup");
    assert_eq!(
        item_cols,
        vec![
            (
                "remind_at".to_owned(),
                "timestamp with time zone".to_owned(),
                "timestamptz".to_owned(),
                "YES".to_owned(),
            ),
            (
                "reminder_mode".to_owned(),
                "text".to_owned(),
                "text".to_owned(),
                "YES".to_owned(),
            ),
            (
                "reminder_offsets".to_owned(),
                "ARRAY".to_owned(),
                "_int4".to_owned(),
                "YES".to_owned(),
            ),
        ],
        "0033 must add nullable reminder_mode, reminder_offsets, remind_at to items"
    );

    let digest_view_col: Option<(String, String)> = sqlx::query_as(
        "SELECT data_type, is_nullable
         FROM information_schema.columns
         WHERE table_schema = 'public'
           AND table_name = 'notification_deliveries'
           AND column_name = 'digest_view_id'",
    )
    .fetch_optional(&db.pool)
    .await
    .expect("notification_deliveries.digest_view_id lookup");
    assert_eq!(
        digest_view_col,
        Some(("uuid".to_owned(), "YES".to_owned())),
        "0033 must add nullable uuid digest_view_id to notification_deliveries"
    );

    // Проверяем частичный индекс `idx_items_remind_at_open`.
    let indexdef: Option<String> = sqlx::query_scalar(
        "SELECT indexdef
         FROM pg_indexes
         WHERE schemaname = 'public'
           AND tablename = 'items'
           AND indexname = 'idx_items_remind_at_open'",
    )
    .fetch_optional(&db.pool)
    .await
    .expect("idx_items_remind_at_open lookup");
    let indexdef = indexdef.expect("0033 must create idx_items_remind_at_open");
    assert!(
        indexdef.contains("(remind_at)"),
        "idx_items_remind_at_open must index remind_at: {indexdef}"
    );
    assert!(
        indexdef.contains("status = 'open'")
            && indexdef.contains("deleted_at IS NULL")
            && indexdef.contains("remind_at IS NOT NULL"),
        "idx_items_remind_at_open must have partial predicate on open, non-deleted, non-null remind_at: {indexdef}"
    );

    // Проверяем отсутствие FK с `notification_deliveries` на `saved_views`.
    let fk_count: i64 = sqlx::query_scalar(
        "SELECT count(*)
         FROM pg_constraint
         WHERE contype = 'f'
           AND conrelid = 'public.notification_deliveries'::regclass
           AND confrelid = 'public.saved_views'::regclass",
    )
    .fetch_one(&db.pool)
    .await
    .expect("FK check for notification_deliveries -> saved_views");
    assert_eq!(
        fk_count, 0,
        "notification_deliveries.digest_view_id must intentionally have no FK to saved_views"
    );

    let household = support::create_household(&db.pool).await;
    let item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Проверить ограничения 0033"),
    )
    .await;
    let remind_at = chrono::Utc::now() + chrono::Duration::hours(2);

    // Валидные значения `reminder_mode`: NULL, 'default', 'mute', 'custom' (1 и 3 элемента).
    for (mode, offsets, at) in [
        (None, None, None),
        (None, None, Some(remind_at)),
        (Some("default"), None, None),
        (Some("default"), None, Some(remind_at)),
        (Some("mute"), None, None),
        (Some("custom"), Some(vec![60_i32]), None),
        (
            Some("custom"),
            Some(vec![1440_i32, 120, 15]),
            Some(remind_at),
        ),
    ] {
        sqlx::query(
            "UPDATE items
             SET reminder_mode = $1, reminder_offsets = $2, remind_at = $3
             WHERE id = $4",
        )
        .bind(mode)
        .bind(&offsets)
        .bind(at)
        .bind(item.id)
        .execute(&db.pool)
        .await
        .unwrap_or_else(|err| {
            panic!("valid combination ({mode:?}, {offsets:?}, {at:?}) must succeed: {err}")
        });
    }

    // Невалидное значение `reminder_mode` отклоняется.
    let bad_mode = sqlx::query(
        "UPDATE items
         SET reminder_mode = 'muted', reminder_offsets = NULL, remind_at = NULL
         WHERE id = $1",
    )
    .bind(item.id)
    .execute(&db.pool)
    .await;
    assert_check_violation(&bad_mode, "items_reminder_mode_check");

    // `items_reminder_offsets_chk`: запрещает offsets при NULL/'default'/'mute',
    // и запрещает NULL / пустой / >3 элементов при 'custom'.
    for (mode, offsets) in [
        (None, Some(vec![60_i32])),
        (Some("default"), Some(vec![60_i32])),
        (Some("mute"), Some(vec![60_i32])),
        (Some("custom"), None),
        (Some("custom"), Some(vec![])),
        (Some("custom"), Some(vec![1440_i32, 120, 60, 15])),
    ] {
        let res = sqlx::query(
            "UPDATE items
             SET reminder_mode = $1, reminder_offsets = $2, remind_at = NULL
             WHERE id = $3",
        )
        .bind(mode)
        .bind(&offsets)
        .bind(item.id)
        .execute(&db.pool)
        .await;
        assert_check_violation(&res, "items_reminder_offsets_chk");
    }

    // `items_reminder_mute_remind_at_chk`: запрещает 'mute' с не-NULL `remind_at`.
    let mute_with_remind_at = sqlx::query(
        "UPDATE items
         SET reminder_mode = 'mute', reminder_offsets = NULL, remind_at = $1
         WHERE id = $2",
    )
    .bind(remind_at)
    .bind(item.id)
    .execute(&db.pool)
    .await;
    assert_check_violation(&mute_with_remind_at, "items_reminder_mute_remind_at_chk");

    // `notification_deliveries.digest_view_id`: принимает UUID и не блокирует удаление `saved_views`.
    let saved_view_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO saved_views (id, household_id, scope, owner_user_id, name, filter_json)
         VALUES ($1, $2, 'household', NULL, 'Утренний вид', '{}'::jsonb)",
    )
    .bind(saved_view_id)
    .bind(household.household_id)
    .execute(&db.pool)
    .await
    .expect("insert saved_view");

    let delivery_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, digest_view_id, created_at, updated_at
         )
         VALUES ($1, $2, $3, NULL, 'digest:2026-12-25', 'digest',
                 'sent', now(), $4, now(), now())",
    )
    .bind(delivery_id)
    .bind(household.household_id)
    .bind(household.owner_id)
    .bind(saved_view_id)
    .execute(&db.pool)
    .await
    .expect("insert digest delivery with digest_view_id");

    // Удаление сохранённого вида не блокируется и не затирает `digest_view_id`.
    sqlx::query("DELETE FROM saved_views WHERE id = $1")
        .bind(saved_view_id)
        .execute(&db.pool)
        .await
        .expect("deleting saved_view must not be blocked by notification_deliveries");

    let stored_view_id: Option<Uuid> =
        sqlx::query_scalar("SELECT digest_view_id FROM notification_deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_one(&db.pool)
            .await
            .expect("fetch digest_view_id after saved_view deletion");
    assert_eq!(
        stored_view_id,
        Some(saved_view_id),
        "digest_view_id must be preserved after saved_view deletion"
    );
}

/// 0033 применяется поверх схемы `0001..0032` с существующими `items` и
/// `notification_deliveries`, сохраняет `NULL` у старых строк и допускает
/// имитацию отката на `0001..0032` с `set_ignore_missing(true)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flexible_reminders_migration_applies_over_0032_and_supports_rollback() {
    let db = support::empty_db().await;
    let dir = std::env::temp_dir().join(format!(
        "tasklerq-migrations-0032-flexible-reminders-{}",
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("temporary migration directory");
    copy_migrations_through(32, &dir);

    let before = Migrator::new(dir.as_path())
        .await
        .expect("a migrator through 0032 should resolve");
    before
        .run(&db.pool)
        .await
        .context("migrations through 0032 should apply")
        .expect("migrations through 0032");

    let household = support::create_household(&db.pool).await;

    // Вставляем `items` и `notification_deliveries` прямым SQL в схеме 0001..0032.
    let task_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source,
             created_by_user_id, position, version
         )
         VALUES ($1, $2, $3, 'Оплатить счета', 'open', 'normal', 'telegram', $4, 0, 1)",
    )
    .bind(task_id)
    .bind(household.household_id)
    .bind(household.tasks_list_id)
    .bind(household.owner_id)
    .execute(&db.pool)
    .await
    .expect("task item on 0001..0032");

    let delivery_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, created_at, updated_at
         )
         VALUES ($1, $2, $3, NULL, 'digest:2026-12-24', 'digest',
                 'sent', now(), now(), now())",
    )
    .bind(delivery_id)
    .bind(household.household_id)
    .bind(household.owner_id)
    .execute(&db.pool)
    .await
    .expect("digest delivery on 0001..0032");

    // Проверяем, что 0033 не вызывает `uuidv7()` (совместимость с PG 15+).
    let migration_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations/0033_flexible_reminders.sql");
    let migration_sql =
        std::fs::read_to_string(&migration_path).expect("0033_flexible_reminders.sql must exist");
    let executable_sql: String = migration_sql
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !executable_sql.to_ascii_lowercase().contains("uuidv7("),
        "0033 must not call uuidv7() to stay compatible with PostgreSQL 15+"
    );

    MIGRATOR
        .run(&db.pool)
        .await
        .expect("0033 must apply over existing 0001..0032 schema and data");

    let applied_33: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 33 AND success)",
    )
    .fetch_one(&db.pool)
    .await
    .expect("0033 migration record lookup");
    assert!(applied_33, "0033 must be recorded in _sqlx_migrations");

    // У существующих строк новые колонки должны быть NULL.
    let existing_item_fields: (
        Option<String>,
        Option<Vec<i32>>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT reminder_mode, reminder_offsets, remind_at FROM items WHERE id = $1",
    )
    .bind(task_id)
    .fetch_one(&db.pool)
    .await
    .expect("existing item reminder columns after 0033");
    assert_eq!(existing_item_fields, (None, None, None));

    let existing_digest_view: Option<Uuid> =
        sqlx::query_scalar("SELECT digest_view_id FROM notification_deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_one(&db.pool)
            .await
            .expect("existing delivery digest_view_id after 0033");
    assert_eq!(existing_digest_view, None);

    // Записываем новые поля после апгрейда на 0033.
    let expected_remind_at = chrono::DateTime::parse_from_rfc3339("2026-12-26T09:30:00Z")
        .expect("valid rfc3339")
        .with_timezone(&chrono::Utc);
    let expected_offsets = vec![1440_i32, 60];
    sqlx::query(
        "UPDATE items
         SET reminder_mode = 'custom', reminder_offsets = $1, remind_at = $2
         WHERE id = $3",
    )
    .bind(&expected_offsets)
    .bind(expected_remind_at)
    .bind(task_id)
    .execute(&db.pool)
    .await
    .expect("update item with 0033 reminder fields");

    let expected_view_id = Uuid::now_v7();
    sqlx::query("UPDATE notification_deliveries SET digest_view_id = $1 WHERE id = $2")
        .bind(expected_view_id)
        .bind(delivery_id)
        .execute(&db.pool)
        .await
        .expect("update notification_deliveries with digest_view_id");

    // Имитация отката на схемы 0001..0032 с `set_ignore_missing(true)`.
    let mut rollback = Migrator::new(dir.as_path())
        .await
        .expect("migrator through 0032 should resolve");
    rollback.set_ignore_missing(true);
    rollback
        .run(&db.pool)
        .await
        .expect("0001..0032 migrator must succeed when 0033 is already applied");

    // Старые операции (вставка без новых колонок, списки, элементы, поиск) работают без ошибок.
    let legacy_item_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source,
             created_by_user_id, position, version
         )
         VALUES ($1, $2, $3, 'Старая вставка после отката', 'open', 'normal', 'telegram', $4, 1, 1)",
    )
    .bind(legacy_item_id)
    .bind(household.household_id)
    .bind(household.tasks_list_id)
    .bind(household.owner_id)
    .execute(&db.pool)
    .await
    .expect("legacy items INSERT without 0033 columns must succeed");

    let legacy_delivery_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, created_at, updated_at
         )
         VALUES ($1, $2, $3, NULL, 'digest:2026-12-25', 'digest',
                 'pending', now(), now(), now())",
    )
    .bind(legacy_delivery_id)
    .bind(household.household_id)
    .bind(household.owner_id)
    .execute(&db.pool)
    .await
    .expect("legacy notification_deliveries INSERT without digest_view_id must succeed");

    let mut conn = db.pool.acquire().await.expect("connection");
    let visible_lists = lists::list(&mut conn, household.household_id)
        .await
        .expect("lists::list must succeed after rollback");
    assert_eq!(visible_lists.len(), 3);

    let task_items =
        items::list_by_list(&mut conn, household.household_id, household.tasks_list_id)
            .await
            .expect("items::list_by_list must succeed after rollback");
    let task_ids: Vec<Uuid> = task_items.iter().map(|i| i.id).collect();
    assert!(
        task_ids.contains(&task_id) && task_ids.contains(&legacy_item_id),
        "both pre- and post-rollback items must be readable: {task_ids:?}"
    );

    let filters = SearchFilters {
        spec: FilterSpec {
            q: Some("счета".into()),
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        chrono::Utc::now(),
        &filters,
    )
    .await
    .expect("items::search must succeed after rollback");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![task_id],
        "search must keep returning existing items after rollback"
    );

    // Записанные после 0033 значения сохранены.
    let preserved_item: (
        Option<String>,
        Option<Vec<i32>>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT reminder_mode, reminder_offsets, remind_at FROM items WHERE id = $1",
    )
    .bind(task_id)
    .fetch_one(&db.pool)
    .await
    .expect("preserved item 0033 columns after rollback");
    assert_eq!(
        preserved_item,
        (
            Some("custom".to_owned()),
            Some(expected_offsets),
            Some(expected_remind_at),
        )
    );

    let preserved_view_id: Option<Uuid> =
        sqlx::query_scalar("SELECT digest_view_id FROM notification_deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_one(&db.pool)
            .await
            .expect("preserved digest_view_id after rollback");
    assert_eq!(preserved_view_id, Some(expected_view_id));

    std::fs::remove_dir_all(&dir).ok();
}
