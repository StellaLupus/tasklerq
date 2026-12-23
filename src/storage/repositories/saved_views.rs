//! Репозиторий сохранённых видов поиска (`saved_views`).

use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::search::{AssigneeFilter, FilterSpec, SavedView, SavedViewScope};
use crate::domain::validation::normalize_text;

use super::{lists, users};

/// Максимальное число сохранённых видов в одной области видимости
/// (на household для `household`, на пользователя для `personal`).
pub const MAX_SAVED_VIEWS_PER_SCOPE: i64 = 20;

/// Максимальная длина названия сохранённого вида.
pub const MAX_SAVED_VIEW_NAME: usize = 64;

const COLUMNS: &str =
    "id, household_id, scope, owner_user_id, name, filter_json, created_at, updated_at";

/// Устаревшие ссылки внутри `FilterSpec` сохранённого вида.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StaleViewRefs {
    /// Список из `filter.list_id` удалён или архивирован.
    pub list_unavailable: bool,
    /// Участник из `filter.assignee = User(uid)` удалён или не принадлежит household.
    pub assignee_unavailable: bool,
}

impl StaleViewRefs {
    /// Нет ли устаревших ссылок.
    pub fn is_empty(&self) -> bool {
        !self.list_unavailable && !self.assignee_unavailable
    }
}

#[derive(sqlx::FromRow)]
struct SavedViewRow {
    id: Uuid,
    household_id: Uuid,
    scope: String,
    owner_user_id: Option<Uuid>,
    name: String,
    filter_json: Json<FilterSpec>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl SavedViewRow {
    fn into_domain(self) -> Result<SavedView, DomainError> {
        Ok(SavedView {
            id: self.id,
            household_id: self.household_id,
            scope: parse_scope(&self.scope)?,
            owner_user_id: self.owner_user_id,
            name: self.name,
            filter: self.filter_json.0,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

fn scope_to_str(scope: SavedViewScope) -> &'static str {
    match scope {
        SavedViewScope::Household => "household",
        SavedViewScope::Personal => "personal",
    }
}

fn parse_scope(value: &str) -> Result<SavedViewScope, DomainError> {
    match value {
        "household" => Ok(SavedViewScope::Household),
        "personal" => Ok(SavedViewScope::Personal),
        other => Err(DomainError::Validation(format!(
            "unknown saved view scope: {other}"
        ))),
    }
}

/// Все `household`-виды household и `personal`-виды указанного участника.
///
/// Семейные виды идут раньше личных (`ORDER BY scope, created_at, id`).
pub async fn list_for_user(
    conn: &mut PgConnection,
    household_id: Uuid,
    user_id: Uuid,
) -> Result<Vec<SavedView>, DomainError> {
    let rows = sqlx::query_as::<_, SavedViewRow>(&format!(
        "SELECT {COLUMNS}
         FROM saved_views
         WHERE household_id = $1
           AND (scope = 'household' OR (scope = 'personal' AND owner_user_id = $2))
         ORDER BY scope, created_at, id"
    ))
    .bind(household_id)
    .bind(user_id)
    .fetch_all(conn)
    .await?;

    rows.into_iter().map(SavedViewRow::into_domain).collect()
}

/// Только семейные (`scope = 'household'`) виды household.
pub async fn list_household(
    conn: &mut PgConnection,
    household_id: Uuid,
) -> Result<Vec<SavedView>, DomainError> {
    let rows = sqlx::query_as::<_, SavedViewRow>(&format!(
        "SELECT {COLUMNS}
         FROM saved_views
         WHERE household_id = $1 AND scope = 'household'
         ORDER BY created_at, id"
    ))
    .bind(household_id)
    .fetch_all(conn)
    .await?;

    rows.into_iter().map(SavedViewRow::into_domain).collect()
}

/// Все виды household для экспорта: семейные и личные активных участников.
pub async fn list_for_export(
    conn: &mut PgConnection,
    household_id: Uuid,
) -> Result<Vec<SavedView>, DomainError> {
    let rows = sqlx::query_as::<_, SavedViewRow>(
        "SELECT sv.id, sv.household_id, sv.scope, sv.owner_user_id, sv.name, sv.filter_json,
                sv.created_at, sv.updated_at
         FROM saved_views sv
         LEFT JOIN users u ON u.id = sv.owner_user_id
         WHERE sv.household_id = $1
           AND (sv.scope = 'household' OR u.deleted_at IS NULL)
         ORDER BY sv.scope, sv.created_at, sv.id",
    )
    .bind(household_id)
    .fetch_all(conn)
    .await?;

    rows.into_iter().map(SavedViewRow::into_domain).collect()
}

/// Получить видимый сохранённый вид.
///
/// Возвращает `DomainError::NotFound`, если вид не существует, принадлежит
/// другому household либо имеет `scope = Personal` и `viewer_user_id != Some(owner_user_id)`.
pub async fn get_visible(
    conn: &mut PgConnection,
    household_id: Uuid,
    view_id: Uuid,
    viewer_user_id: Option<Uuid>,
) -> Result<SavedView, DomainError> {
    let row = sqlx::query_as::<_, SavedViewRow>(&format!(
        "SELECT {COLUMNS}
         FROM saved_views
         WHERE id = $1 AND household_id = $2
           AND (scope = 'household' OR (scope = 'personal' AND owner_user_id = $3))"
    ))
    .bind(view_id)
    .bind(household_id)
    .bind(viewer_user_id)
    .fetch_optional(conn)
    .await?
    .ok_or(DomainError::NotFound)?;

    row.into_domain()
}

/// Создать сохранённый вид.
///
/// Проверка лимита [`MAX_SAVED_VIEWS_PER_SCOPE`] сериализуется через
/// `FOR NO KEY UPDATE` по строке `households` (для `Household`) или `users`
/// (для `Personal`). Вызывающая сторона должна вызывать функцию внутри
/// транзакции.
pub async fn create(
    conn: &mut PgConnection,
    household_id: Uuid,
    scope: SavedViewScope,
    owner_user_id: Option<Uuid>,
    name: &str,
    filter: FilterSpec,
    now: DateTime<Utc>,
) -> Result<SavedView, DomainError> {
    match (scope, owner_user_id) {
        (SavedViewScope::Household, None) | (SavedViewScope::Personal, Some(_)) => {}
        (SavedViewScope::Household, Some(_)) => {
            return Err(DomainError::Validation(
                "household saved view must not have owner_user_id".into(),
            ));
        }
        (SavedViewScope::Personal, None) => {
            return Err(DomainError::Validation(
                "personal saved view requires owner_user_id".into(),
            ));
        }
    }

    let name = normalize_text(name, MAX_SAVED_VIEW_NAME, "saved view name")?;
    let filter = filter.normalize_and_validate()?;

    match scope {
        SavedViewScope::Household => {
            users::lock_household(conn, household_id).await?;
        }
        SavedViewScope::Personal => {
            sqlx::query(
                "SELECT id FROM households WHERE id = $1 AND deleted_at IS NULL FOR KEY SHARE",
            )
            .bind(household_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(DomainError::NotFound)?;

            let owner_id = owner_user_id.expect("personal scope requires owner_user_id");
            let active: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM users
                 WHERE id = $1 AND household_id = $2 AND deleted_at IS NULL
                 FOR NO KEY UPDATE",
            )
            .bind(owner_id)
            .bind(household_id)
            .fetch_optional(&mut *conn)
            .await?;
            if active.is_none() {
                return Err(DomainError::Validation(
                    "owner_user_id is not an active member of this household".into(),
                ));
            }
        }
    }

    validate_filter_refs(conn, household_id, &filter).await?;

    match scope {
        SavedViewScope::Household => {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM saved_views
                 WHERE household_id = $1 AND scope = 'household'",
            )
            .bind(household_id)
            .fetch_one(&mut *conn)
            .await?;
            if count >= MAX_SAVED_VIEWS_PER_SCOPE {
                return Err(DomainError::conflict(format!(
                    "household cannot have more than {MAX_SAVED_VIEWS_PER_SCOPE} saved views"
                )));
            }
        }
        SavedViewScope::Personal => {
            let owner_id = owner_user_id.expect("personal scope requires owner_user_id");
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM saved_views
                 WHERE household_id = $1 AND scope = 'personal' AND owner_user_id = $2",
            )
            .bind(household_id)
            .bind(owner_id)
            .fetch_one(&mut *conn)
            .await?;
            if count >= MAX_SAVED_VIEWS_PER_SCOPE {
                return Err(DomainError::conflict(format!(
                    "user cannot have more than {MAX_SAVED_VIEWS_PER_SCOPE} personal saved views"
                )));
            }
        }
    }

    let result = sqlx::query_as::<_, SavedViewRow>(&format!(
        "INSERT INTO saved_views (
             id, household_id, scope, owner_user_id, name, filter_json, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $7)
         RETURNING {COLUMNS}"
    ))
    .bind(Uuid::now_v7())
    .bind(household_id)
    .bind(scope_to_str(scope))
    .bind(owner_user_id)
    .bind(&name)
    .bind(Json(&filter))
    .bind(now)
    .fetch_one(&mut *conn)
    .await;

    match result {
        Ok(row) => row.into_domain(),
        Err(error) if is_unique_violation(&error) => Err(DomainError::conflict(
            "saved view with this name already exists",
        )),
        Err(error) => Err(error.into()),
    }
}

/// Обновить название и/или фильтр видимого сохранённого вида.
///
/// `scope` и `owner_user_id` неизменяемы. Валидация `filter` выполняется только
/// при `filter: Some(...)`, чтобы переименование вида с устаревшей ссылкой на
/// архивный/удалённый список или ушедшего участника проходило без ошибки; при
/// `filter: None` колонка `filter_json` в БД не перезаписывается. Вызывающая
/// сторона должна вызывать функцию внутри транзакции (блокировка `FOR UPDATE`).
pub async fn update(
    conn: &mut PgConnection,
    household_id: Uuid,
    view_id: Uuid,
    viewer_user_id: Option<Uuid>,
    name: Option<&str>,
    filter: Option<FilterSpec>,
    now: DateTime<Utc>,
) -> Result<SavedView, DomainError> {
    let current = sqlx::query_as::<_, SavedViewRow>(&format!(
        "SELECT {COLUMNS}
         FROM saved_views
         WHERE id = $1 AND household_id = $2
           AND (scope = 'household' OR (scope = 'personal' AND owner_user_id = $3))
         FOR UPDATE"
    ))
    .bind(view_id)
    .bind(household_id)
    .bind(viewer_user_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(DomainError::NotFound)?;

    if name.is_none() && filter.is_none() {
        return current.into_domain();
    }

    let next_name = match name {
        Some(name) => normalize_text(name, MAX_SAVED_VIEW_NAME, "saved view name")?,
        None => current.name,
    };

    let next_filter = match filter {
        Some(filter) => {
            let filter = filter.normalize_and_validate()?;
            validate_filter_refs(conn, household_id, &filter).await?;
            Some(filter)
        }
        None => None,
    };

    let result = sqlx::query_as::<_, SavedViewRow>(&format!(
        "UPDATE saved_views
         SET name = $3,
             filter_json = COALESCE($4, filter_json),
             updated_at = $5
         WHERE id = $1 AND household_id = $2
           AND (scope = 'household' OR (scope = 'personal' AND owner_user_id = $6))
         RETURNING {COLUMNS}"
    ))
    .bind(view_id)
    .bind(household_id)
    .bind(&next_name)
    .bind(next_filter.as_ref().map(Json))
    .bind(now)
    .bind(viewer_user_id)
    .fetch_optional(&mut *conn)
    .await;

    match result {
        Ok(Some(row)) => row.into_domain(),
        Ok(None) => Err(DomainError::NotFound),
        Err(error) if is_unique_violation(&error) => Err(DomainError::conflict(
            "saved view with this name already exists",
        )),
        Err(error) => Err(error.into()),
    }
}

/// Удалить видимый сохранённый вид.
pub async fn delete(
    conn: &mut PgConnection,
    household_id: Uuid,
    view_id: Uuid,
    viewer_user_id: Option<Uuid>,
) -> Result<(), DomainError> {
    let result = sqlx::query(
        "DELETE FROM saved_views
         WHERE id = $1 AND household_id = $2
           AND (scope = 'household' OR (scope = 'personal' AND owner_user_id = $3))",
    )
    .bind(view_id)
    .bind(household_id)
    .bind(viewer_user_id)
    .execute(conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(DomainError::NotFound);
    }
    Ok(())
}

/// Удалить все личные (`scope = 'personal'`) сохранённые виды участника.
pub async fn delete_personal_for_user(
    conn: &mut PgConnection,
    household_id: Uuid,
    user_id: Uuid,
) -> Result<u64, DomainError> {
    let result = sqlx::query(
        "DELETE FROM saved_views
         WHERE household_id = $1 AND scope = 'personal' AND owner_user_id = $2",
    )
    .bind(household_id)
    .bind(user_id)
    .execute(conn)
    .await?;

    Ok(result.rows_affected())
}

/// Проверить, ссылается ли `filter` на архивный/удалённый список или ушедшего
/// участника.
pub async fn describe_stale_refs(
    conn: &mut PgConnection,
    household_id: Uuid,
    filter: &FilterSpec,
) -> Result<StaleViewRefs, DomainError> {
    let list_unavailable = match filter.list_id {
        Some(list_id) => match lists::get_visible(conn, household_id, list_id).await {
            Ok(_) => false,
            Err(DomainError::NotFound) => true,
            Err(error) => return Err(error),
        },
        None => false,
    };

    let assignee_unavailable = match filter.assignee {
        AssigneeFilter::User(user_id) => match users::get(conn, household_id, user_id).await {
            Ok(_) => false,
            Err(DomainError::NotFound) => true,
            Err(error) => return Err(error),
        },
        AssigneeFilter::Any | AssigneeFilter::Mine | AssigneeFilter::Unassigned => false,
    };

    Ok(StaleViewRefs {
        list_unavailable,
        assignee_unavailable,
    })
}

async fn validate_filter_refs(
    conn: &mut PgConnection,
    household_id: Uuid,
    filter: &FilterSpec,
) -> Result<(), DomainError> {
    if let Some(list_id) = filter.list_id {
        let list = match lists::get_visible(conn, household_id, list_id).await {
            Ok(list) => list,
            Err(DomainError::NotFound) => {
                return Err(DomainError::Validation("list not found or archived".into()));
            }
            Err(error) => return Err(error),
        };
        if let Some(kind) = filter.list_kind
            && kind != list.kind
        {
            return Err(DomainError::Validation(
                "list_kind does not match the selected list".into(),
            ));
        }
    }

    if let AssigneeFilter::User(user_id) = filter.assignee {
        match users::get(conn, household_id, user_id).await {
            Ok(_) => {}
            Err(DomainError::NotFound) => {
                return Err(DomainError::Validation(
                    "assignee user is not an active member of this household".into(),
                ));
            }
            Err(error) => return Err(error),
        }
    }

    Ok(())
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Database(database) if database.is_unique_violation()
    )
}
