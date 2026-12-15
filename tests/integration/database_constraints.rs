//! Интеграционные тесты ограничений схемы.

use crate::support;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use tasklerq::domain::models::{ItemSource, ListKind};
use tasklerq::storage::repositories::lists;

fn error_code(error: &sqlx::Error) -> Option<String> {
    match error {
        sqlx::Error::Database(database) => database.code().map(|code| code.into_owned()),
        _ => None,
    }
}

fn constraint_name(error: &sqlx::Error) -> Option<String> {
    match error {
        sqlx::Error::Database(database) => database.constraint().map(str::to_owned),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn insert_item_with_ends(
    conn: &mut PgConnection,
    household_id: Uuid,
    list_id: Uuid,
    suffix: &str,
    due_at: Option<DateTime<Utc>>,
    due_date: Option<NaiveDate>,
    end_at: Option<DateTime<Utc>>,
    end_date: Option<NaiveDate>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source,
             due_at, due_date, end_at, end_date, position, version
         )
         VALUES ($1, $2, $3, $4, 'open', 'normal', 'api', $5, $6, $7, $8, 0, 1)",
    )
    .bind(Uuid::now_v7())
    .bind(household_id)
    .bind(list_id)
    .bind(format!("item {suffix}"))
    .bind(due_at)
    .bind(due_date)
    .bind(end_at)
    .bind(end_date)
    .execute(conn)
    .await
    .map(|_| ())
}

async fn insert_minimal_item(
    conn: &mut PgConnection,
    household_id: Uuid,
    list_id: Uuid,
    suffix: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version
         )
         VALUES ($1, $2, $3, $4, 'open', 'normal', 'api', 0, 1)",
    )
    .bind(Uuid::now_v7())
    .bind(household_id)
    .bind(list_id)
    .bind(format!("item {suffix}"))
    .execute(conn)
    .await
    .map(|_| ())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item_checks_reject_invalid_rows() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let both_due = sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source,
             due_at, due_date, position, version
         )
         VALUES ($1, $2, $3, 'both due', 'open', 'normal', 'api',
                 '2026-11-01T10:00:00Z', '2026-11-01', 0, 1)",
    )
    .bind(Uuid::now_v7())
    .bind(household.household_id)
    .bind(household.tasks_list_id)
    .execute(&mut *conn)
    .await
    .expect_err("due_at and due_date must be exclusive");
    assert_eq!(error_code(&both_due).as_deref(), Some("23514"));

    let zero_quantity = sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source,
             quantity, position, version
         )
         VALUES ($1, $2, $3, 'zero', 'open', 'normal', 'api', 0, 0, 1)",
    )
    .bind(Uuid::now_v7())
    .bind(household.household_id)
    .bind(household.shopping_list_id)
    .execute(&mut *conn)
    .await
    .expect_err("quantity must be positive");
    assert_eq!(error_code(&zero_quantity).as_deref(), Some("23514"));

    let weekly_without_days = sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version,
             recurrence_freq, recurrence_interval, recurrence_timezone, recurrence_anchor_date
         )
         VALUES ($1, $2, $3, 'weekly', 'open', 'normal', 'api', 0, 1,
                 'weekly', 1, 'Europe/Moscow', '2026-01-01')",
    )
    .bind(Uuid::now_v7())
    .bind(household.household_id)
    .bind(household.tasks_list_id)
    .execute(&mut *conn)
    .await
    .expect_err("weekly recurrence needs weekdays");
    assert_eq!(error_code(&weekly_without_days).as_deref(), Some("23514"));

    let monthly_without_rule = sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version,
             recurrence_freq, recurrence_interval, recurrence_timezone, recurrence_anchor_date
         )
         VALUES ($1, $2, $3, 'monthly', 'open', 'normal', 'api', 0, 1,
                 'monthly', 1, 'Europe/Moscow', '2026-01-31')",
    )
    .bind(Uuid::now_v7())
    .bind(household.household_id)
    .bind(household.tasks_list_id)
    .execute(&mut *conn)
    .await
    .expect_err("monthly recurrence needs month_rule");
    assert_eq!(error_code(&monthly_without_rule).as_deref(), Some("23514"));

    let slot_without_rule = sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version,
             recurrence_occurrence_date
         )
         VALUES ($1, $2, $3, 'slot', 'open', 'normal', 'api', 0, 1, '2026-11-10')",
    )
    .bind(Uuid::now_v7())
    .bind(household.household_id)
    .bind(household.tasks_list_id)
    .execute(&mut *conn)
    .await
    .expect_err("an occurrence slot needs a recurrence rule");
    assert_eq!(error_code(&slot_without_rule).as_deref(), Some("23514"));

    let time_without_slot_date = sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version,
             recurrence_freq, recurrence_interval, recurrence_byweekday,
             recurrence_timezone, recurrence_anchor_date, recurrence_occurrence_time
         )
         VALUES ($1, $2, $3, 'time slot', 'open', 'normal', 'api', 0, 1,
                 'weekly', 1, ARRAY[2]::smallint[], 'Europe/Moscow', '2026-11-10', '09:00')",
    )
    .bind(Uuid::now_v7())
    .bind(household.household_id)
    .bind(household.tasks_list_id)
    .execute(&mut *conn)
    .await
    .expect_err("an occurrence time needs a slot date");
    assert_eq!(
        error_code(&time_without_slot_date).as_deref(),
        Some("23514")
    );

    insert_minimal_item(
        &mut conn,
        household.household_id,
        household.tasks_list_id,
        "valid",
    )
    .await
    .expect("valid item should insert");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_end_columns_are_checked_by_the_database() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let due_at = "2026-11-11T14:00:00Z"
        .parse::<DateTime<Utc>>()
        .expect("due_at");
    let end_after = "2026-11-11T15:30:00Z"
        .parse::<DateTime<Utc>>()
        .expect("end_at");
    let end_equal = due_at;
    let end_before = "2026-11-11T13:00:00Z"
        .parse::<DateTime<Utc>>()
        .expect("end_at");
    let due_date = NaiveDate::from_ymd_opt(2026, 11, 11).expect("due_date");
    let end_same_day = due_date;
    let end_before_day = NaiveDate::from_ymd_opt(2026, 11, 10).expect("end_date");

    let cases = [
        (
            "end_at without due_at",
            None,
            None,
            Some(end_after),
            None,
            "items_end_at_after_due_at",
        ),
        (
            "end_at equal to due_at",
            Some(due_at),
            None,
            Some(end_equal),
            None,
            "items_end_at_after_due_at",
        ),
        (
            "end_at before due_at",
            Some(due_at),
            None,
            Some(end_before),
            None,
            "items_end_at_after_due_at",
        ),
        (
            "end_date without due_date",
            None,
            None,
            None,
            Some(end_same_day),
            "items_end_date_not_before_due_date",
        ),
        (
            "end_date before due_date",
            None,
            Some(due_date),
            None,
            Some(end_before_day),
            "items_end_date_not_before_due_date",
        ),
        // `items_end_exclusive` избыточно: оба конца одновременно требовали бы
        // и `due_at`, и `due_date`, а их запрещает `items_due_exclusive`.
        // В этом случае нарушено и `items_end_date_not_before_due_date`
        // (`end_date` задан без `due_date`), и PostgreSQL сообщает его, а не
        // `items_end_exclusive`.
        (
            "both end_at and end_date",
            Some(due_at),
            None,
            Some(end_after),
            Some(end_same_day),
            "items_end_date_not_before_due_date",
        ),
    ];

    for (suffix, due_at, due_date, end_at, end_date, constraint) in cases {
        let error = insert_item_with_ends(
            &mut conn,
            household.household_id,
            household.tasks_list_id,
            suffix,
            due_at,
            due_date,
            end_at,
            end_date,
        )
        .await
        .expect_err(suffix);
        assert_eq!(error_code(&error).as_deref(), Some("23514"), "{suffix}");
        assert_eq!(
            constraint_name(&error).as_deref(),
            Some(constraint),
            "{suffix}"
        );
    }

    insert_item_with_ends(
        &mut conn,
        household.household_id,
        household.tasks_list_id,
        "valid end_at",
        Some(due_at),
        None,
        Some(end_after),
        None,
    )
    .await
    .expect("a timed end after the start should insert");

    insert_item_with_ends(
        &mut conn,
        household.household_id,
        household.tasks_list_id,
        "valid end_date",
        None,
        Some(due_date),
        None,
        Some(end_same_day),
    )
    .await
    .expect("an all-day end on the start day should insert");

    insert_item_with_ends(
        &mut conn,
        household.household_id,
        household.tasks_list_id,
        "no end",
        Some(due_at),
        None,
        None,
        None,
    )
    .await
    .expect("a start without an end should still insert");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tenant_foreign_key_and_unique_indexes_are_enforced() {
    let db = support::db().await;
    let first = support::create_household(&db.pool).await;
    let second = support::create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let foreign_list = sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source, position, version
         )
         VALUES ($1, $2, $3, 'foreign list', 'open', 'normal', 'api', 0, 1)",
    )
    .bind(Uuid::now_v7())
    .bind(first.household_id)
    .bind(second.tasks_list_id)
    .execute(&mut *conn)
    .await
    .expect_err("item list must belong to the same household");
    assert_eq!(error_code(&foreign_list).as_deref(), Some("23503"));

    let second_default = sqlx::query(
        "INSERT INTO lists (
             id, household_id, kind, name, is_default, is_archived, position
         )
         VALUES ($1, $2, 'tasks', 'Другое', true, false, 2)",
    )
    .bind(Uuid::now_v7())
    .bind(first.household_id)
    .execute(&mut *conn)
    .await
    .expect_err("only one default list per kind");
    assert_eq!(error_code(&second_default).as_deref(), Some("23505"));

    let duplicate_name = sqlx::query(
        "INSERT INTO lists (
             id, household_id, kind, name, is_default, is_archived, position
         )
         VALUES ($1, $2, 'checklist', 'зАдачи', false, false, 2)",
    )
    .bind(Uuid::now_v7())
    .bind(first.household_id)
    .execute(&mut *conn)
    .await
    .expect_err("list names are unique case-insensitively");
    assert_eq!(error_code(&duplicate_name).as_deref(), Some("23505"));

    let tag = sqlx::query("INSERT INTO tags (id, household_id, name) VALUES ($1, $2, 'Дом')")
        .bind(Uuid::now_v7())
        .bind(first.household_id)
        .execute(&mut *conn)
        .await
        .expect("tag");
    let _ = tag;
    let duplicate_tag =
        sqlx::query("INSERT INTO tags (id, household_id, name) VALUES ($1, $2, 'дом')")
            .bind(Uuid::now_v7())
            .bind(first.household_id)
            .execute(&mut *conn)
            .await
            .expect_err("tag names are unique case-insensitively");
    assert_eq!(error_code(&duplicate_tag).as_deref(), Some("23505"));

    let extra_list = lists::create(
        &mut conn,
        first.household_id,
        ListKind::Checklist,
        "Дача",
        Utc::now(),
    )
    .await
    .expect("additional list");
    assert_eq!(extra_list.kind, ListKind::Checklist);
    let _ = ItemSource::Api;
}
