//! Элементы: создание, карточка, изменение и жизненный цикл.

use axum::Json;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use uuid::Uuid;

use crate::auth::tokens::AuthContext;
use crate::domain::models::{Actor, ItemSource, ListKind, NewItem};
use crate::domain::recurrence::parse_timezone;
use crate::domain::shopping::ShoppingSortMode;
use crate::domain::validation::validate_new_item;
use crate::storage::repositories::{households, items, lists, shopping};

use super::super::error::ApiError;
use super::super::router::AppState;
use super::dto::{
    ActorRequest, CreateItemRequest, ItemResponse, ItemsResponse, UpdateItemRequest, VersionRequest,
};
use super::{
    ApiJson, OptionalApiJson, WriteAuth, commit, connection, ensure_active_member,
    integration_actor_for, parse_uuid, require_read, require_write, transaction,
};

fn parse_path_id(raw: &str) -> Result<Uuid, ApiError> {
    parse_uuid(Some(raw), "id").map(|id| id.expect("Some input yields Some UUID"))
}

fn set_once(slot: &mut Option<String>, value: String, field: &str) -> Result<(), ApiError> {
    if slot.is_some() {
        return Err(ApiError::validation(format!(
            "duplicate query parameter: {field}"
        )));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_list_sort_query(raw: Option<&str>) -> Result<ShoppingSortMode, ApiError> {
    let mut sort_raw = None;
    let mut store_id_raw = None;

    if let Some(raw) = raw {
        for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
            match key.as_ref() {
                "sort" => set_once(&mut sort_raw, value.into_owned(), "sort")?,
                "store_id" => set_once(&mut store_id_raw, value.into_owned(), "store_id")?,
                // Неизвестные query-ключи игнорируются.
                _ => {}
            }
        }
    }

    let store_id = parse_uuid(store_id_raw.as_deref(), "store_id")?;

    match sort_raw.as_deref() {
        None | Some("default") => {
            if store_id.is_some() {
                return Err(ApiError::validation(
                    "store_id is only allowed when sort=store",
                ));
            }
            Ok(ShoppingSortMode::Default)
        }
        Some("category") => {
            if store_id.is_some() {
                return Err(ApiError::validation(
                    "store_id is only allowed when sort=store",
                ));
            }
            Ok(ShoppingSortMode::Category)
        }
        Some("store") => match store_id {
            Some(store_id) => Ok(ShoppingSortMode::Store(store_id)),
            None => Err(ApiError::validation("store_id is required when sort=store")),
        },
        Some(_) => Err(ApiError::validation(
            "sort must be one of default, category, store",
        )),
    }
}

pub(super) async fn resolve_item_actor(
    conn: &mut sqlx::PgConnection,
    household_id: Uuid,
    source: Option<ItemSource>,
    actor_user_id: Option<Uuid>,
) -> Result<Actor, ApiError> {
    let user_id = match actor_user_id {
        Some(uid) => Some(ensure_active_member(conn, household_id, uid, "actor_user_id").await?),
        None => None,
    };
    Ok(integration_actor_for(
        source.unwrap_or(ItemSource::Api),
        user_id,
    ))
}

/// Элементы списка.
pub async fn list(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(list_id): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Json<ItemsResponse>, ApiError> {
    require_read(&state, &auth).await?;

    let list_id = parse_path_id(&list_id)?;
    let mode = parse_list_sort_query(raw_query.as_deref())?;

    let mut conn = connection(&state).await?;
    let list = lists::get_visible(&mut conn, auth.household_id, list_id).await?;
    if mode != ShoppingSortMode::Default && list.kind != ListKind::Shopping {
        return Err(ApiError::validation(
            "sort is only supported for shopping lists",
        ));
    }
    if let ShoppingSortMode::Store(store_id) = mode {
        shopping::get_store(&mut conn, auth.household_id, store_id).await?;
    }

    let items = items::list_by_list_sorted(&mut conn, auth.household_id, list_id, mode).await?;
    Ok(Json(ItemsResponse {
        items: items.into_iter().map(ItemResponse::from).collect(),
    }))
}

/// Создать задачу или позицию списка.
pub async fn create(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    Path(list_id): Path<String>,
    ApiJson(request): ApiJson<CreateItemRequest>,
) -> Result<(StatusCode, Json<ItemResponse>), ApiError> {
    let list_id = parse_path_id(&list_id)?;
    let now = state.now();

    let mut tx = transaction(&state).await?;
    let source = request.source.unwrap_or(ItemSource::Api);
    let actor = resolve_item_actor(
        &mut tx,
        auth.household_id,
        Some(source),
        request.actor_user_id,
    )
    .await?;
    let list = lists::get_visible(&mut tx, auth.household_id, list_id).await?;
    let household = households::get(&mut tx, auth.household_id).await?;
    let timezone = parse_timezone(&household.timezone)?;
    let today = now.with_timezone(&timezone).date_naive();

    let new_item = NewItem {
        list_id,
        title: request.title,
        notes: request.notes,
        priority: request.priority.unwrap_or_default(),
        due_at: request.due_at,
        due_date: request.due_date,
        end_at: request.end_at,
        end_date: request.end_date,
        assignee_user_id: request.assignee_user_id,
        source,
        quantity: request.quantity,
        unit: request.unit,
        tags: request.tags,
        subtasks: request.subtasks,
        recurrence: request.recurrence,
        category_id: request.category_id,
        reminder_mode: request.reminder_mode.map(Into::into),
        reminder_offsets: request.reminder_offsets,
        remind_at: request.remind_at,
    };
    let validated = validate_new_item(list.kind, &household.timezone, new_item, today)?;

    let item = items::create(
        &mut tx,
        auth.household_id,
        &actor,
        list_id,
        validated,
        request.assignee_user_id,
        now,
    )
    .await?;
    commit(tx).await?;

    Ok((StatusCode::CREATED, Json(ItemResponse::from(item))))
}

/// Карточка элемента.
pub async fn get(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(id): Path<Uuid>,
) -> Result<Json<ItemResponse>, ApiError> {
    require_read(&state, &auth).await?;
    let mut conn = connection(&state).await?;
    let item = items::get(&mut conn, auth.household_id, id).await?;
    Ok(Json(ItemResponse::from(item)))
}

/// Изменить элемент.
pub async fn update(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<UpdateItemRequest>,
) -> Result<Json<ItemResponse>, ApiError> {
    let id = parse_path_id(&id)?;

    let mut tx = transaction(&state).await?;
    let actor = resolve_item_actor(
        &mut tx,
        auth.household_id,
        request.source,
        request.actor_user_id,
    )
    .await?;
    let household = households::get(&mut tx, auth.household_id).await?;
    let item = items::update(
        &mut tx,
        auth.household_id,
        &actor,
        id,
        request.version,
        request.patch.into(),
        &household.timezone,
        state.now(),
    )
    .await?;
    commit(tx).await?;

    Ok(Json(ItemResponse::from(item)))
}

/// Мягко удалить элемент.
pub async fn delete(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(id): Path<Uuid>,
    OptionalApiJson(body): OptionalApiJson<ActorRequest>,
) -> Result<StatusCode, ApiError> {
    require_write(&state, &auth).await?;

    let mut tx = transaction(&state).await?;
    let body = body.unwrap_or_default();
    let actor =
        resolve_item_actor(&mut tx, auth.household_id, body.source, body.actor_user_id).await?;
    items::soft_delete(&mut tx, auth.household_id, &actor, id, chrono::Utc::now()).await?;
    commit(tx).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Завершить элемент.
pub async fn complete(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(id): Path<Uuid>,
    OptionalApiJson(body): OptionalApiJson<VersionRequest>,
) -> Result<Json<ItemResponse>, ApiError> {
    require_write(&state, &auth).await?;

    let mut tx = transaction(&state).await?;
    let body = body.unwrap_or_default();
    let actor =
        resolve_item_actor(&mut tx, auth.household_id, body.source, body.actor_user_id).await?;
    let household = households::get(&mut tx, auth.household_id).await?;
    let item = items::complete(
        &mut tx,
        auth.household_id,
        &actor,
        id,
        body.version,
        &household.timezone,
        chrono::Utc::now(),
    )
    .await?;
    commit(tx).await?;

    Ok(Json(ItemResponse::from(item)))
}

/// Открыть завершённый элемент.
pub async fn reopen(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(id): Path<Uuid>,
    OptionalApiJson(body): OptionalApiJson<VersionRequest>,
) -> Result<Json<ItemResponse>, ApiError> {
    require_write(&state, &auth).await?;

    let mut tx = transaction(&state).await?;
    let body = body.unwrap_or_default();
    let actor =
        resolve_item_actor(&mut tx, auth.household_id, body.source, body.actor_user_id).await?;
    let item = items::reopen(
        &mut tx,
        auth.household_id,
        &actor,
        id,
        body.version,
        chrono::Utc::now(),
    )
    .await?;
    commit(tx).await?;

    Ok(Json(ItemResponse::from(item)))
}

/// Отменить последнее действие над элементом.
pub async fn undo(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(id): Path<Uuid>,
    OptionalApiJson(body): OptionalApiJson<ActorRequest>,
) -> Result<Json<ItemResponse>, ApiError> {
    require_write(&state, &auth).await?;

    let mut tx = transaction(&state).await?;
    let body = body.unwrap_or_default();
    let actor =
        resolve_item_actor(&mut tx, auth.household_id, body.source, body.actor_user_id).await?;
    let item = items::undo_last(&mut tx, auth.household_id, &actor, id, chrono::Utc::now()).await?;
    commit(tx).await?;

    Ok(Json(ItemResponse::from(item)))
}
