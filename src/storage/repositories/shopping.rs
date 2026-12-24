//! Репозиторий категорий покупок, магазинов и памяти автокатегоризации.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::shopping::{
    CategoryMemoryEntry, DEFAULT_SHOPPING_CATEGORIES, MAX_CATEGORY_MEMORY, MAX_SHOPPING_CATEGORIES,
    MAX_SHOPPING_NAME, MAX_SHOPPING_STORES, ShoppingCategory, ShoppingStore,
    normalize_shopping_title,
};
use crate::domain::validation::normalize_text;

use super::users;

const CATEGORY_COLUMNS: &str = "id, household_id, name, position, created_at, updated_at";
const STORE_COLUMNS: &str = "id, household_id, name, created_at, updated_at";

/// Направление сдвига отдела в порядке магазина.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveDirection {
    /// Сдвинуть отдел выше (к началу списка).
    Up,
    /// Сдвинуть отдел ниже (к концу списка).
    Down,
}

#[derive(sqlx::FromRow)]
struct CategoryRow {
    id: Uuid,
    household_id: Uuid,
    name: String,
    position: i32,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl CategoryRow {
    fn into_domain(self) -> ShoppingCategory {
        ShoppingCategory {
            id: self.id,
            household_id: self.household_id,
            name: self.name,
            position: self.position,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct StoreRow {
    id: Uuid,
    household_id: Uuid,
    name: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl StoreRow {
    fn into_domain(self, category_ids: Vec<Uuid>) -> ShoppingStore {
        ShoppingStore {
            id: self.id,
            household_id: self.household_id,
            name: self.name,
            category_ids,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// Предзаполнить 11 стартовых отделов для нового или существующего household.
///
/// Идемпотентна: конфликты по уникальному индексу `(household_id, lower(name))`
/// игнорируются (`ON CONFLICT DO NOTHING`).
pub async fn seed_default_categories(
    conn: &mut PgConnection,
    household_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let ids: Vec<Uuid> = (0..DEFAULT_SHOPPING_CATEGORIES.len())
        .map(|_| Uuid::now_v7())
        .collect();
    let names: Vec<&str> = DEFAULT_SHOPPING_CATEGORIES.to_vec();
    let positions: Vec<i32> = (0..DEFAULT_SHOPPING_CATEGORIES.len())
        .map(|pos| i32::try_from(pos).expect("default shopping categories count fits in i32"))
        .collect();

    sqlx::query(
        "INSERT INTO shopping_categories (id, household_id, name, position, created_at, updated_at)
         SELECT id, $1, name, position, $5, $5
         FROM UNNEST($2::uuid[], $3::text[], $4::int4[]) AS t(id, name, position)
         ON CONFLICT DO NOTHING",
    )
    .bind(household_id)
    .bind(&ids)
    .bind(&names)
    .bind(&positions)
    .bind(now)
    .execute(conn)
    .await?;

    Ok(())
}

/// Список отделов покупок household в порядке `position ASC, id ASC`.
pub async fn list_categories(
    conn: &mut PgConnection,
    household_id: Uuid,
) -> Result<Vec<ShoppingCategory>, DomainError> {
    let rows = sqlx::query_as::<_, CategoryRow>(&format!(
        "SELECT {CATEGORY_COLUMNS}
         FROM shopping_categories
         WHERE household_id = $1
         ORDER BY position ASC, id ASC"
    ))
    .bind(household_id)
    .fetch_all(conn)
    .await?;

    Ok(rows.into_iter().map(CategoryRow::into_domain).collect())
}

/// Получить отдел покупок household (`NotFound` для отсутствующего или чужого).
pub async fn get_category(
    conn: &mut PgConnection,
    household_id: Uuid,
    category_id: Uuid,
) -> Result<ShoppingCategory, DomainError> {
    let row = sqlx::query_as::<_, CategoryRow>(&format!(
        "SELECT {CATEGORY_COLUMNS}
         FROM shopping_categories
         WHERE id = $1 AND household_id = $2"
    ))
    .bind(category_id)
    .bind(household_id)
    .fetch_optional(conn)
    .await?
    .ok_or(DomainError::NotFound)?;

    Ok(row.into_domain())
}

/// Проверить существование отдела в household под блокировкой `FOR KEY SHARE`.
///
/// Предотвращает гонку `23503` с конкурентным `delete_category` и задаёт
/// единый порядок блокировок `shopping_categories` → `items`.
pub async fn category_exists_for_share(
    conn: &mut PgConnection,
    household_id: Uuid,
    category_id: Uuid,
) -> Result<bool, DomainError> {
    let found: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM shopping_categories
         WHERE id = $1 AND household_id = $2
         FOR KEY SHARE",
    )
    .bind(category_id)
    .bind(household_id)
    .fetch_optional(conn)
    .await?;

    Ok(found.is_some())
}

/// Заблокировать отделы household в детерминированном порядке `id ASC` через `FOR KEY SHARE`.
pub async fn lock_categories_for_share(
    conn: &mut PgConnection,
    household_id: Uuid,
    category_ids: &[Uuid],
) -> Result<(), DomainError> {
    if category_ids.is_empty() {
        return Ok(());
    }
    let mut sorted = category_ids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let _locked: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM shopping_categories
         WHERE household_id = $1 AND id = ANY($2)
         ORDER BY id
         FOR KEY SHARE",
    )
    .bind(household_id)
    .bind(&sorted)
    .fetch_all(conn)
    .await?;

    Ok(())
}

/// Проверить принадлежность отдела household под блокировкой `FOR KEY SHARE`.
///
/// Предотвращает гонку `23503` с конкурентным `delete_category` при записи `items`.
pub async fn ensure_category(
    conn: &mut PgConnection,
    household_id: Uuid,
    category_id: Uuid,
) -> Result<(), DomainError> {
    if !category_exists_for_share(conn, household_id, category_id).await? {
        return Err(DomainError::Validation(
            "category not found in household".into(),
        ));
    }
    Ok(())
}

/// Создать отдел покупок в household.
///
/// Проверка лимита [`MAX_SHOPPING_CATEGORIES`] сериализуется через
/// `FOR NO KEY UPDATE` на `households`. Вставка выполняется внутри вложенного
/// `SAVEPOINT`, чтобы перехват дубликата (`23505`) не переводил внешнюю
/// транзакцию PostgreSQL в состояние `25P02`.
pub async fn create_category(
    conn: &mut PgConnection,
    household_id: Uuid,
    name: &str,
    now: DateTime<Utc>,
) -> Result<ShoppingCategory, DomainError> {
    let name = normalize_text(name, MAX_SHOPPING_NAME, "name")?;

    let mut tx = conn.begin().await?;
    users::lock_household(&mut tx, household_id).await?;

    let (count, next_position): (i64, i32) = sqlx::query_as(
        "SELECT count(*)::bigint, COALESCE(MAX(position) + 1, 0)
         FROM shopping_categories
         WHERE household_id = $1",
    )
    .bind(household_id)
    .fetch_one(&mut *tx)
    .await?;

    let limit = i64::try_from(MAX_SHOPPING_CATEGORIES).expect("MAX_SHOPPING_CATEGORIES fits i64");
    if count >= limit {
        tx.rollback().await?;
        return Err(DomainError::conflict(format!(
            "household cannot have more than {MAX_SHOPPING_CATEGORIES} shopping categories"
        )));
    }

    let mut sp = tx.begin().await?;
    let inserted = sqlx::query_as::<_, CategoryRow>(&format!(
        "INSERT INTO shopping_categories (id, household_id, name, position, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $5)
         RETURNING {CATEGORY_COLUMNS}"
    ))
    .bind(Uuid::now_v7())
    .bind(household_id)
    .bind(&name)
    .bind(next_position)
    .bind(now)
    .fetch_one(&mut *sp)
    .await;

    match inserted {
        Ok(row) => {
            sp.commit().await?;
            tx.commit().await?;
            Ok(row.into_domain())
        }
        Err(error) if is_unique_violation(&error) => {
            sp.rollback().await?;
            tx.rollback().await?;
            Err(DomainError::conflict(
                "shopping category with this name already exists",
            ))
        }
        Err(error) => {
            sp.rollback().await?;
            tx.rollback().await?;
            Err(error.into())
        }
    }
}

/// Переименовать отдел покупок household.
///
/// Обновление выполняется внутри вложенного `SAVEPOINT`, чтобы перехват
/// дубликата (`23505`) не переводил внешнюю транзакцию в `25P02`.
pub async fn rename_category(
    conn: &mut PgConnection,
    household_id: Uuid,
    category_id: Uuid,
    name: &str,
    now: DateTime<Utc>,
) -> Result<ShoppingCategory, DomainError> {
    let name = normalize_text(name, MAX_SHOPPING_NAME, "name")?;

    let mut sp = conn.begin().await?;
    let updated = sqlx::query_as::<_, CategoryRow>(&format!(
        "UPDATE shopping_categories
         SET name = $1, updated_at = $2
         WHERE id = $3 AND household_id = $4
         RETURNING {CATEGORY_COLUMNS}"
    ))
    .bind(&name)
    .bind(now)
    .bind(category_id)
    .bind(household_id)
    .fetch_optional(&mut *sp)
    .await;

    match updated {
        Ok(Some(row)) => {
            sp.commit().await?;
            Ok(row.into_domain())
        }
        Ok(None) => {
            sp.commit().await?;
            Err(DomainError::NotFound)
        }
        Err(error) if is_unique_violation(&error) => {
            sp.rollback().await?;
            Err(DomainError::conflict(
                "shopping category with this name already exists",
            ))
        }
        Err(error) => {
            sp.rollback().await?;
            Err(error.into())
        }
    }
}

/// Удалить отдел покупок household.
///
/// Блокирует строку категории `FOR UPDATE`, обнуляет `items.category_id` и
/// продвигает `items.updated_at` (без инкремента `version`, чтобы инкрементальный
/// снапшот HA увидел изменение, не ломая открытые редакторы), затем удаляет отдел.
pub async fn delete_category(
    conn: &mut PgConnection,
    household_id: Uuid,
    category_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let mut tx = conn.begin().await?;

    let locked: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM shopping_categories
         WHERE id = $1 AND household_id = $2
         FOR UPDATE",
    )
    .bind(category_id)
    .bind(household_id)
    .fetch_optional(&mut *tx)
    .await?;

    if locked.is_none() {
        tx.rollback().await?;
        return Err(DomainError::NotFound);
    }

    sqlx::query(
        "UPDATE items
         SET category_id = NULL, updated_at = $3
         WHERE household_id = $1 AND category_id = $2 AND deleted_at IS NULL",
    )
    .bind(household_id)
    .bind(category_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "DELETE FROM shopping_categories
         WHERE id = $1 AND household_id = $2",
    )
    .bind(category_id)
    .bind(household_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(())
}

/// Переставить отделы покупок household.
///
/// Требует точный полный набор всех `id` отделов household без дубликатов.
pub async fn reorder_categories(
    conn: &mut PgConnection,
    household_id: Uuid,
    category_ids: &[Uuid],
    now: DateTime<Utc>,
) -> Result<Vec<ShoppingCategory>, DomainError> {
    let mut seen = HashSet::with_capacity(category_ids.len());
    for &id in category_ids {
        if !seen.insert(id) {
            return Err(DomainError::Validation(
                "duplicate category_id in order".into(),
            ));
        }
    }

    let mut tx = conn.begin().await?;
    users::lock_household(&mut tx, household_id).await?;

    let existing: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM shopping_categories WHERE household_id = $1")
            .bind(household_id)
            .fetch_all(&mut *tx)
            .await?;

    if existing.len() != category_ids.len() || !existing.iter().all(|id| seen.contains(id)) {
        tx.rollback().await?;
        return Err(DomainError::Validation(
            "category_ids must contain every category in household exactly once".into(),
        ));
    }

    if !category_ids.is_empty() {
        let positions: Vec<i32> = (0..category_ids.len())
            .map(|pos| i32::try_from(pos).expect("category count fits in i32"))
            .collect();

        sqlx::query(
            "UPDATE shopping_categories AS c
             SET position = ord.pos, updated_at = $3
             FROM UNNEST($1::uuid[], $2::int4[]) AS ord(id, pos)
             WHERE c.id = ord.id AND c.household_id = $4",
        )
        .bind(category_ids)
        .bind(&positions)
        .bind(now)
        .bind(household_id)
        .execute(&mut *tx)
        .await?;
    }

    let updated = list_categories(&mut tx, household_id).await?;
    tx.commit().await?;
    Ok(updated)
}

/// Список магазинов household с их настроенными `category_ids`.
pub async fn list_stores(
    conn: &mut PgConnection,
    household_id: Uuid,
) -> Result<Vec<ShoppingStore>, DomainError> {
    let store_rows = sqlx::query_as::<_, StoreRow>(&format!(
        "SELECT {STORE_COLUMNS}
         FROM shopping_stores
         WHERE household_id = $1
         ORDER BY created_at ASC, id ASC"
    ))
    .bind(household_id)
    .fetch_all(&mut *conn)
    .await?;

    if store_rows.is_empty() {
        return Ok(Vec::new());
    }

    let links: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT store_id, category_id
         FROM shopping_store_categories
         WHERE household_id = $1
         ORDER BY store_id ASC, position ASC, category_id ASC",
    )
    .bind(household_id)
    .fetch_all(&mut *conn)
    .await?;

    let mut by_store: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for (store_id, category_id) in links {
        by_store.entry(store_id).or_default().push(category_id);
    }

    Ok(store_rows
        .into_iter()
        .map(|row| {
            let category_ids = by_store.remove(&row.id).unwrap_or_default();
            row.into_domain(category_ids)
        })
        .collect())
}

/// Получить магазин household (`NotFound` для отсутствующего или чужого).
pub async fn get_store(
    conn: &mut PgConnection,
    household_id: Uuid,
    store_id: Uuid,
) -> Result<ShoppingStore, DomainError> {
    let row = sqlx::query_as::<_, StoreRow>(&format!(
        "SELECT {STORE_COLUMNS}
         FROM shopping_stores
         WHERE id = $1 AND household_id = $2"
    ))
    .bind(store_id)
    .bind(household_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(DomainError::NotFound)?;

    let category_ids = fetch_store_category_ids(conn, household_id, store_id).await?;
    Ok(row.into_domain(category_ids))
}

/// Создать магазин в household.
///
/// Проверка лимита [`MAX_SHOPPING_STORES`] сериализуется через
/// `FOR NO KEY UPDATE` на `households`, вставка выполняется внутри вложенного
/// `SAVEPOINT` для перехвата `23505` без `25P02`.
pub async fn create_store(
    conn: &mut PgConnection,
    household_id: Uuid,
    name: &str,
    now: DateTime<Utc>,
) -> Result<ShoppingStore, DomainError> {
    let name = normalize_text(name, MAX_SHOPPING_NAME, "name")?;

    let mut tx = conn.begin().await?;
    users::lock_household(&mut tx, household_id).await?;

    let count: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM shopping_stores WHERE household_id = $1")
            .bind(household_id)
            .fetch_one(&mut *tx)
            .await?;

    let limit = i64::try_from(MAX_SHOPPING_STORES).expect("MAX_SHOPPING_STORES fits i64");
    if count >= limit {
        tx.rollback().await?;
        return Err(DomainError::conflict(format!(
            "household cannot have more than {MAX_SHOPPING_STORES} shopping stores"
        )));
    }

    let mut sp = tx.begin().await?;
    let inserted = sqlx::query_as::<_, StoreRow>(&format!(
        "INSERT INTO shopping_stores (id, household_id, name, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $4)
         RETURNING {STORE_COLUMNS}"
    ))
    .bind(Uuid::now_v7())
    .bind(household_id)
    .bind(&name)
    .bind(now)
    .fetch_one(&mut *sp)
    .await;

    match inserted {
        Ok(row) => {
            sp.commit().await?;
            tx.commit().await?;
            Ok(row.into_domain(Vec::new()))
        }
        Err(error) if is_unique_violation(&error) => {
            sp.rollback().await?;
            tx.rollback().await?;
            Err(DomainError::conflict(
                "shopping store with this name already exists",
            ))
        }
        Err(error) => {
            sp.rollback().await?;
            tx.rollback().await?;
            Err(error.into())
        }
    }
}

/// Переименовать магазин household.
///
/// Обновление выполняется внутри вложенного `SAVEPOINT` для перехвата `23505`
/// без `25P02`, возвращает полный [`ShoppingStore`] с его `category_ids`.
pub async fn rename_store(
    conn: &mut PgConnection,
    household_id: Uuid,
    store_id: Uuid,
    name: &str,
    now: DateTime<Utc>,
) -> Result<ShoppingStore, DomainError> {
    let name = normalize_text(name, MAX_SHOPPING_NAME, "name")?;

    let mut sp = conn.begin().await?;
    let updated = sqlx::query_as::<_, StoreRow>(&format!(
        "UPDATE shopping_stores
         SET name = $1, updated_at = $2
         WHERE id = $3 AND household_id = $4
         RETURNING {STORE_COLUMNS}"
    ))
    .bind(&name)
    .bind(now)
    .bind(store_id)
    .bind(household_id)
    .fetch_optional(&mut *sp)
    .await;

    match updated {
        Ok(Some(row)) => {
            let category_ids = fetch_store_category_ids(&mut sp, household_id, store_id).await?;
            sp.commit().await?;
            Ok(row.into_domain(category_ids))
        }
        Ok(None) => {
            sp.commit().await?;
            Err(DomainError::NotFound)
        }
        Err(error) if is_unique_violation(&error) => {
            sp.rollback().await?;
            Err(DomainError::conflict(
                "shopping store with this name already exists",
            ))
        }
        Err(error) => {
            sp.rollback().await?;
            Err(error.into())
        }
    }
}

/// Удалить магазин household (`NotFound` для отсутствующего или чужого).
pub async fn delete_store(
    conn: &mut PgConnection,
    household_id: Uuid,
    store_id: Uuid,
) -> Result<(), DomainError> {
    let result = sqlx::query(
        "DELETE FROM shopping_stores
         WHERE id = $1 AND household_id = $2",
    )
    .bind(store_id)
    .bind(household_id)
    .execute(conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(DomainError::NotFound);
    }
    Ok(())
}

/// Задать индивидуальный порядок отделов магазина.
///
/// Допускает частичный список и пустой `category_ids: []` (сброс индивидуального
/// порядка). Отклоняет дубликаты и отсутствующие/чужие `category_id` (`Validation`).
pub async fn set_store_order(
    conn: &mut PgConnection,
    household_id: Uuid,
    store_id: Uuid,
    category_ids: &[Uuid],
    now: DateTime<Utc>,
) -> Result<ShoppingStore, DomainError> {
    let mut seen = HashSet::with_capacity(category_ids.len());
    for &id in category_ids {
        if !seen.insert(id) {
            return Err(DomainError::Validation(
                "duplicate category_id in store order".into(),
            ));
        }
    }

    let mut tx = conn.begin().await?;

    let locked: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM shopping_stores
         WHERE id = $1 AND household_id = $2
         FOR UPDATE",
    )
    .bind(store_id)
    .bind(household_id)
    .fetch_optional(&mut *tx)
    .await?;

    if locked.is_none() {
        tx.rollback().await?;
        return Err(DomainError::NotFound);
    }

    if !category_ids.is_empty() {
        let valid_ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM shopping_categories
             WHERE household_id = $1 AND id = ANY($2)
             FOR KEY SHARE",
        )
        .bind(household_id)
        .bind(category_ids)
        .fetch_all(&mut *tx)
        .await?;

        if valid_ids.len() < category_ids.len() {
            tx.rollback().await?;
            return Err(DomainError::Validation(
                "category_ids contains unknown or foreign category".into(),
            ));
        }
    }

    replace_store_categories(&mut tx, household_id, store_id, category_ids).await?;
    let updated_row = touch_store(&mut tx, household_id, store_id, now).await?;
    tx.commit().await?;

    Ok(updated_row.into_domain(category_ids.to_vec()))
}

/// Сдвинуть отдел на 1 позицию вверх или вниз в порядке магазина.
///
/// Если в `shopping_store_categories` меньше строк, чем категорий у household,
/// перед сдвигом материализует полный эффективный порядок (настроенные отделы
/// магазина + оставшиеся отделы household по `shopping_categories.position`),
/// чтобы сдвиг вниз последнего настроенного отдела корректно менял его местами
/// с первым ненастроенным. На краях списка (`0` / `len - 1`) сдвиг безопасен.
pub async fn move_category_in_store(
    conn: &mut PgConnection,
    household_id: Uuid,
    store_id: Uuid,
    category_id: Uuid,
    direction: MoveDirection,
    now: DateTime<Utc>,
) -> Result<ShoppingStore, DomainError> {
    let mut tx = conn.begin().await?;

    let locked: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM shopping_stores
         WHERE id = $1 AND household_id = $2
         FOR UPDATE",
    )
    .bind(store_id)
    .bind(household_id)
    .fetch_optional(&mut *tx)
    .await?;

    if locked.is_none() {
        tx.rollback().await?;
        return Err(DomainError::NotFound);
    }

    let all_categories: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM shopping_categories
         WHERE household_id = $1
         ORDER BY position ASC, id ASC
         FOR KEY SHARE",
    )
    .bind(household_id)
    .fetch_all(&mut *tx)
    .await?;

    if !all_categories.contains(&category_id) {
        tx.rollback().await?;
        return Err(DomainError::NotFound);
    }

    let configured = fetch_store_category_ids(&mut tx, household_id, store_id).await?;
    let configured_set: HashSet<Uuid> = configured.iter().copied().collect();

    let mut effective = Vec::with_capacity(all_categories.len());
    effective.extend(configured);
    for id in all_categories {
        if !configured_set.contains(&id) {
            effective.push(id);
        }
    }

    if let Some(idx) = effective.iter().position(|&id| id == category_id) {
        match direction {
            MoveDirection::Up if idx > 0 => effective.swap(idx, idx - 1),
            MoveDirection::Down if idx + 1 < effective.len() => effective.swap(idx, idx + 1),
            MoveDirection::Up | MoveDirection::Down => {}
        }
    }

    replace_store_categories(&mut tx, household_id, store_id, &effective).await?;
    let updated_row = touch_store(&mut tx, household_id, store_id, now).await?;
    tx.commit().await?;

    Ok(updated_row.into_domain(effective))
}

/// Найти запомненный отдел для названия покупки в памяти household.
///
/// Возвращает `Ok(None)` без обращения к БД, если `normalize_shopping_title`
/// вернул `None`.
pub async fn lookup_memory(
    conn: &mut PgConnection,
    household_id: Uuid,
    raw_title: &str,
) -> Result<Option<Uuid>, DomainError> {
    let Some(normalized) = normalize_shopping_title(raw_title) else {
        return Ok(None);
    };

    let category_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT category_id
         FROM shopping_category_memory
         WHERE household_id = $1 AND normalized_title = $2",
    )
    .bind(household_id)
    .bind(&normalized)
    .fetch_optional(conn)
    .await?;

    Ok(category_id)
}

/// Запомнить отдел для названия покупки в памяти household.
///
/// Выполняет upsert и вытесняет сверх [`MAX_CATEGORY_MEMORY`] (2000) самые старые
/// записи этого household по `(updated_at ASC, normalized_title ASC)`.
/// Возвращает `Ok(())` без обращения к БД, если `normalize_shopping_title`
/// вернул `None`.
pub async fn remember_category(
    conn: &mut PgConnection,
    household_id: Uuid,
    raw_title: &str,
    category_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let Some(normalized) = normalize_shopping_title(raw_title) else {
        return Ok(());
    };

    let mut tx = conn.begin().await?;

    sqlx::query(
        "INSERT INTO shopping_category_memory (household_id, normalized_title, category_id, updated_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (household_id, normalized_title)
         DO UPDATE SET category_id = EXCLUDED.category_id, updated_at = EXCLUDED.updated_at",
    )
    .bind(household_id)
    .bind(&normalized)
    .bind(category_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    let limit = i64::try_from(MAX_CATEGORY_MEMORY).expect("MAX_CATEGORY_MEMORY fits i64");
    sqlx::query(
        "DELETE FROM shopping_category_memory
         WHERE household_id = $1
           AND normalized_title IN (
               SELECT normalized_title
               FROM shopping_category_memory
               WHERE household_id = $1
               ORDER BY updated_at DESC, normalized_title DESC
               OFFSET $2
           )",
    )
    .bind(household_id)
    .bind(limit)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(())
}

/// Удалить правило памяти автокатегоризации для названия покупки.
///
/// Возвращает `Ok(())` без обращения к БД, если `normalize_shopping_title`
/// вернул `None`.
pub async fn forget_memory(
    conn: &mut PgConnection,
    household_id: Uuid,
    raw_title: &str,
) -> Result<(), DomainError> {
    let Some(normalized) = normalize_shopping_title(raw_title) else {
        return Ok(());
    };

    sqlx::query(
        "DELETE FROM shopping_category_memory
         WHERE household_id = $1 AND normalized_title = $2",
    )
    .bind(household_id)
    .bind(&normalized)
    .execute(conn)
    .await?;

    Ok(())
}

/// Все записи памяти автокатегоризации household в порядке `normalized_title ASC`.
pub async fn list_memory(
    conn: &mut PgConnection,
    household_id: Uuid,
) -> Result<Vec<CategoryMemoryEntry>, DomainError> {
    #[derive(sqlx::FromRow)]
    struct MemoryRow {
        household_id: Uuid,
        normalized_title: String,
        category_id: Uuid,
        updated_at: DateTime<Utc>,
    }

    let rows = sqlx::query_as::<_, MemoryRow>(
        "SELECT household_id, normalized_title, category_id, updated_at
         FROM shopping_category_memory
         WHERE household_id = $1
         ORDER BY normalized_title ASC",
    )
    .bind(household_id)
    .fetch_all(conn)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| CategoryMemoryEntry {
            household_id: row.household_id,
            normalized_title: row.normalized_title,
            category_id: row.category_id,
            updated_at: row.updated_at,
        })
        .collect())
}

async fn fetch_store_category_ids(
    conn: &mut PgConnection,
    household_id: Uuid,
    store_id: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT category_id
         FROM shopping_store_categories
         WHERE store_id = $1 AND household_id = $2
         ORDER BY position ASC, category_id ASC",
    )
    .bind(store_id)
    .bind(household_id)
    .fetch_all(conn)
    .await
}

async fn replace_store_categories(
    conn: &mut PgConnection,
    household_id: Uuid,
    store_id: Uuid,
    category_ids: &[Uuid],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM shopping_store_categories
         WHERE store_id = $1 AND household_id = $2",
    )
    .bind(store_id)
    .bind(household_id)
    .execute(&mut *conn)
    .await?;

    if !category_ids.is_empty() {
        let positions: Vec<i32> = (0..category_ids.len())
            .map(|pos| i32::try_from(pos).expect("store category count fits in i32"))
            .collect();

        sqlx::query(
            "INSERT INTO shopping_store_categories (store_id, category_id, household_id, position)
             SELECT $1, category_id, $2, pos
             FROM UNNEST($3::uuid[], $4::int4[]) AS ord(category_id, pos)",
        )
        .bind(store_id)
        .bind(household_id)
        .bind(category_ids)
        .bind(&positions)
        .execute(&mut *conn)
        .await?;
    }

    Ok(())
}

async fn touch_store(
    conn: &mut PgConnection,
    household_id: Uuid,
    store_id: Uuid,
    now: DateTime<Utc>,
) -> Result<StoreRow, sqlx::Error> {
    sqlx::query_as::<_, StoreRow>(&format!(
        "UPDATE shopping_stores
         SET updated_at = $1
         WHERE id = $2 AND household_id = $3
         RETURNING {STORE_COLUMNS}"
    ))
    .bind(now)
    .bind(store_id)
    .bind(household_id)
    .fetch_one(conn)
    .await
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Database(database) if database.is_unique_violation()
    )
}
