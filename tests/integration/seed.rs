//! Интеграционные тесты демонстрационных данных.

use crate::support;

use tasklerq::storage::seed;

async fn counts(pool: &sqlx::PgPool) -> (i64, i64, i64, i64, i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT
             (SELECT count(*) FROM households),
             (SELECT count(*) FROM users),
             (SELECT count(*) FROM lists),
             (SELECT count(*) FROM items),
             (SELECT count(*) FROM subtasks),
             (SELECT count(*) FROM item_tags),
             (SELECT count(*) FROM item_events),
             (SELECT count(*) FROM shopping_categories)",
    )
    .fetch_one(pool)
    .await
    .expect("counts")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seed_is_idempotent_and_creates_demo_data() {
    let db = support::isolated_db().await;

    seed::run(&db.pool).await.expect("first seed");
    let first = counts(&db.pool).await;
    seed::run(&db.pool).await.expect("second seed");
    let second = counts(&db.pool).await;
    assert_eq!(first, second, "repeated seed must not create duplicates");

    // База после миграции 0017: «Календарь» уже есть со случайным UUID.
    // Seed не должен падать на уникальности имени и default-списка событий.
    sqlx::query(
        "UPDATE lists
         SET id = gen_random_uuid()
         WHERE kind = 'events'
           AND household_id = (SELECT id FROM households WHERE name = 'Демо-семья')",
    )
    .execute(&db.pool)
    .await
    .expect("simulate the migration-created calendar");
    seed::run(&db.pool)
        .await
        .expect("seed over a migrated database");
    let migrated = counts(&db.pool).await;
    assert_eq!(
        second, migrated,
        "seed must stay idempotent when the events list came from 0017"
    );

    let (households, users, lists, items, subtasks, item_tags, events, categories) = first;
    assert_eq!(households, 1);
    assert_eq!(users, 2);
    assert_eq!(lists, 3);
    assert_eq!(items, 5);
    assert_eq!(subtasks, 2);
    assert_eq!(item_tags, 2);
    assert_eq!(events, 5);
    assert_eq!(categories, 11);

    let (name, timezone): (String, String) =
        sqlx::query_as("SELECT name, timezone FROM households")
            .fetch_one(&db.pool)
            .await
            .expect("household");
    assert_eq!(name, "Демо-семья");
    assert_eq!(timezone, "Europe/Moscow");

    let (title, quantity, unit, status, milk_cat): (String, f64, String, String, Option<String>) =
        sqlx::query_as(
            "SELECT i.title, i.quantity::float8, i.unit, i.status::text, c.name
             FROM items i
             LEFT JOIN shopping_categories c ON c.id = i.category_id
             WHERE i.title = 'Молоко'",
        )
        .fetch_one(&db.pool)
        .await
        .expect("milk");
    assert_eq!(title, "Молоко");
    assert_eq!(quantity, 2.0);
    assert_eq!(unit, "л");
    assert_eq!(status, "open");
    assert_eq!(milk_cat.as_deref(), Some("Молочное и яйца"));

    let bread_cat: Option<String> = sqlx::query_scalar(
        "SELECT c.name
         FROM items i
         LEFT JOIN shopping_categories c ON c.id = i.category_id
         WHERE i.title = 'Хлеб'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("bread");
    assert_eq!(bread_cat.as_deref(), Some("Хлеб и выпечка"));

    let (eggs_status, eggs_completed, eggs_cat): (String, bool, Option<String>) = sqlx::query_as(
        "SELECT i.status::text, i.completed_at IS NOT NULL, c.name
         FROM items i
         LEFT JOIN shopping_categories c ON c.id = i.category_id
         WHERE i.title = 'Яйца'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("eggs");
    assert_eq!(eggs_status, "done");
    assert!(eggs_completed);
    assert_eq!(eggs_cat.as_deref(), Some("Молочное и яйца"));

    // Повторный запуск seed::run не должен перезаписывать изменённый category_id у существующей строки.
    sqlx::query("UPDATE items SET category_id = NULL WHERE title = 'Молоко'")
        .execute(&db.pool)
        .await
        .expect("clear milk category");
    seed::run(&db.pool)
        .await
        .expect("seed after user cleared milk category");
    let milk_cat_after: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT category_id FROM items WHERE title = 'Молоко'")
            .fetch_one(&db.pool)
            .await
            .expect("milk category after re-seed");
    assert_eq!(
        milk_cat_after, None,
        "repeated seed must not overwrite existing item category_id"
    );

    let recurring: (String, i16, String) = sqlx::query_as(
        "SELECT recurrence_freq::text, recurrence_interval, recurrence_timezone
         FROM items WHERE title = 'Вынести мусор'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("recurring task");
    assert_eq!(recurring, ("weekly".into(), 1, "Europe/Moscow".into()));
}
