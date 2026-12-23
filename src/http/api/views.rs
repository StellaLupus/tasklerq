//! REST API сохранённых видов (`/api/v1/views*`).

use axum::Json;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use uuid::Uuid;

use crate::auth::tokens::AuthContext;
use crate::domain::search::{
    AssigneeFilter, DEFAULT_LIMIT, MAX_LIMIT, SavedView, SavedViewScope, SearchCursor,
    SearchFilters, decode_cursor,
};
use crate::storage::repositories::{households, items, saved_views};

use super::super::error::ApiError;
use super::super::router::AppState;
use super::dto::{
    CreateSavedViewRequest, ItemResponse, SavedViewsResponse, SearchItemResponse, SearchResponse,
    UpdateSavedViewRequest,
};
use super::{
    ApiJson, WriteAuth, commit, connection, ensure_active_member, ensure_active_member_user,
    parse_uuid, require_read, require_write, transaction,
};

/// Разобранные параметры строки запроса `GET /api/v1/views/{id}/items`.
#[derive(Debug)]
struct ViewItemsQuery {
    user_id: Option<Uuid>,
    limit: i64,
    cursor: Option<SearchCursor>,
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

fn parse_view_id(raw: &str) -> Result<Uuid, ApiError> {
    parse_uuid(Some(raw), "id").map(|id| id.expect("Some input yields Some UUID"))
}

fn parse_user_id_query(raw: Option<&str>) -> Result<Option<Uuid>, ApiError> {
    let mut user_id_raw = None;
    if let Some(raw) = raw {
        for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
            if key == "user_id" {
                set_once(&mut user_id_raw, value.into_owned(), "user_id")?;
            }
        }
    }
    parse_uuid(user_id_raw.as_deref(), "user_id")
}

fn parse_items_query(raw: Option<&str>) -> Result<ViewItemsQuery, ApiError> {
    let mut user_id_raw = None;
    let mut limit_raw = None;
    let mut cursor_raw = None;

    if let Some(raw) = raw {
        for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
            match key.as_ref() {
                "user_id" => set_once(&mut user_id_raw, value.into_owned(), "user_id")?,
                "limit" => set_once(&mut limit_raw, value.into_owned(), "limit")?,
                "cursor" => set_once(&mut cursor_raw, value.into_owned(), "cursor")?,
                // Неизвестные query-ключи игнорируются.
                _ => {}
            }
        }
    }

    let user_id = parse_uuid(user_id_raw.as_deref(), "user_id")?;
    let limit = match limit_raw.as_deref() {
        Some(value) => value
            .parse::<i64>()
            .map_err(|_| ApiError::validation("limit must be an integer"))?,
        None => DEFAULT_LIMIT,
    };
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ApiError::validation(format!(
            "limit must be between 1 and {MAX_LIMIT}"
        )));
    }
    let cursor = cursor_raw.as_deref().map(decode_cursor).transpose()?;

    Ok(ViewItemsQuery {
        user_id,
        limit,
        cursor,
    })
}

/// `GET /api/v1/views`.
pub async fn list(
    State(state): State<AppState>,
    auth: AuthContext,
    RawQuery(raw_query): RawQuery,
) -> Result<Json<SavedViewsResponse>, ApiError> {
    require_read(&state, &auth).await?;

    let user_id = parse_user_id_query(raw_query.as_deref())?;
    let mut conn = connection(&state).await?;
    let views = match user_id {
        Some(uid) => {
            ensure_active_member(&mut conn, auth.household_id, uid, "user_id").await?;
            saved_views::list_for_user(&mut conn, auth.household_id, uid).await?
        }
        None => saved_views::list_household(&mut conn, auth.household_id).await?,
    };

    Ok(Json(SavedViewsResponse { views }))
}

/// `POST /api/v1/views`.
pub async fn create(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    ApiJson(body): ApiJson<CreateSavedViewRequest>,
) -> Result<(StatusCode, Json<SavedView>), ApiError> {
    match (body.scope, body.owner_user_id) {
        (SavedViewScope::Household, None) | (SavedViewScope::Personal, Some(_)) => {}
        (SavedViewScope::Household, Some(_)) => {
            return Err(ApiError::validation(
                "owner_user_id is not allowed for household saved view",
            ));
        }
        (SavedViewScope::Personal, None) => {
            return Err(ApiError::validation(
                "owner_user_id is required for personal saved view",
            ));
        }
    }

    let mut tx = transaction(&state).await?;
    if let Some(owner_id) = body.owner_user_id {
        ensure_active_member(&mut tx, auth.household_id, owner_id, "owner_user_id").await?;
    }
    let view = saved_views::create(
        &mut tx,
        auth.household_id,
        body.scope,
        body.owner_user_id,
        &body.name,
        body.filter,
        state.now(),
    )
    .await?;
    commit(tx).await?;

    Ok((StatusCode::CREATED, Json(view)))
}

/// `GET /api/v1/views/{id}`.
pub async fn get(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Json<SavedView>, ApiError> {
    require_read(&state, &auth).await?;

    let view_id = parse_view_id(&id)?;
    let user_id = parse_user_id_query(raw_query.as_deref())?;

    let mut conn = connection(&state).await?;
    if let Some(uid) = user_id {
        ensure_active_member(&mut conn, auth.household_id, uid, "user_id").await?;
    }
    let view = saved_views::get_visible(&mut conn, auth.household_id, view_id, user_id).await?;

    Ok(Json(view))
}

/// `PATCH /api/v1/views/{id}`.
pub async fn update(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
    ApiJson(body): ApiJson<UpdateSavedViewRequest>,
) -> Result<Json<SavedView>, ApiError> {
    let view_id = parse_view_id(&id)?;
    let user_id = parse_user_id_query(raw_query.as_deref())?;

    let mut tx = transaction(&state).await?;
    if let Some(uid) = user_id {
        ensure_active_member(&mut tx, auth.household_id, uid, "user_id").await?;
    }
    let view = saved_views::update(
        &mut tx,
        auth.household_id,
        view_id,
        user_id,
        body.name.as_deref(),
        body.filter,
        state.now(),
    )
    .await?;
    commit(tx).await?;

    Ok(Json(view))
}

/// `DELETE /api/v1/views/{id}`.
pub async fn delete(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<StatusCode, ApiError> {
    require_write(&state, &auth).await?;

    let view_id = parse_view_id(&id)?;
    let user_id = parse_user_id_query(raw_query.as_deref())?;

    let mut tx = transaction(&state).await?;
    if let Some(uid) = user_id {
        ensure_active_member(&mut tx, auth.household_id, uid, "user_id").await?;
    }
    saved_views::delete(&mut tx, auth.household_id, view_id, user_id).await?;
    commit(tx).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/v1/views/{id}/items`.
pub async fn items(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Json<SearchResponse>, ApiError> {
    require_read(&state, &auth).await?;

    let view_id = parse_view_id(&id)?;
    let query = parse_items_query(raw_query.as_deref())?;

    let mut conn = connection(&state).await?;
    let viewer = match query.user_id {
        Some(uid) => {
            Some(ensure_active_member_user(&mut conn, auth.household_id, uid, "user_id").await?)
        }
        None => None,
    };

    // Проверка видимости выполняется ДО проверки `mine`, чтобы не раскрывать
    // существование чужого личного вида (404 вместо 422).
    let view =
        saved_views::get_visible(&mut conn, auth.household_id, view_id, query.user_id).await?;

    if view.filter.assignee == AssigneeFilter::Mine && query.user_id.is_none() {
        return Err(ApiError::validation(
            "user_id is required to execute a saved view with mine filter",
        ));
    }

    let household = households::get(&mut conn, auth.household_id).await?;
    let viewer_tz_name = viewer
        .as_ref()
        .and_then(|user| user.timezone.as_deref())
        .unwrap_or(&household.timezone);

    let filters = SearchFilters {
        spec: view.filter,
        viewer_user_id: query.user_id,
        limit: query.limit,
        cursor: query.cursor,
    };
    filters.validate()?;

    let (hits, next_cursor) = items::search(
        &mut conn,
        auth.household_id,
        viewer_tz_name,
        &household.timezone,
        state.now(),
        &filters,
    )
    .await?;

    Ok(Json(SearchResponse {
        items: hits
            .into_iter()
            .map(|hit| SearchItemResponse {
                item: ItemResponse::from(hit.item),
                list_name: hit.list_name,
                list_kind: hit.list_kind,
                rank: hit.rank,
            })
            .collect(),
        next_cursor,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_user_id_query_handles_optional_unknown_and_duplicates() {
        let uid = Uuid::now_v7();
        assert_eq!(parse_user_id_query(None).unwrap(), None);
        assert_eq!(parse_user_id_query(Some("foo=1&bar=2")).unwrap(), None);
        assert_eq!(
            parse_user_id_query(Some(&format!("user_id={uid}&extra=ok"))).unwrap(),
            Some(uid)
        );

        let dup = parse_user_id_query(Some(&format!("user_id={uid}&user_id={uid}"))).unwrap_err();
        assert_eq!(dup.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let bad = parse_user_id_query(Some("user_id=not-a-uuid")).unwrap_err();
        assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn parse_items_query_validates_limit_user_id_and_duplicates() {
        let uid = Uuid::now_v7();
        let parsed = parse_items_query(Some(&format!("user_id={uid}&limit=10&unknown=1")))
            .expect("valid items query");
        assert_eq!(parsed.user_id, Some(uid));
        assert_eq!(parsed.limit, 10);
        assert!(parsed.cursor.is_none());

        for bad in [
            format!("user_id={uid}&user_id={uid}"),
            "limit=10&limit=20".to_owned(),
            "cursor=abc&cursor=def".to_owned(),
            "limit=0".to_owned(),
            "limit=51".to_owned(),
            "limit=abc".to_owned(),
            "cursor=not_base64!".to_owned(),
        ] {
            let err = parse_items_query(Some(&bad)).unwrap_err();
            assert_eq!(
                err.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "expected 422 for: {bad}"
            );
        }
    }
}
