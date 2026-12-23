//! Поиск и фильтры.

use axum::Json;
use axum::extract::{Query, State};
use chrono::Utc;
use serde::Deserialize;

use crate::auth::tokens::AuthContext;
use crate::domain::recurrence::parse_timezone;
use crate::domain::search::{
    AssigneeFilter, DEFAULT_LIMIT, DueBound, FilterSpec, SearchFilters, StatusQuery, decode_cursor,
    parse_due_bound,
};
use crate::storage::repositories::{households, items};

use super::super::error::ApiError;
use super::super::router::AppState;
use super::dto::{ItemResponse, SearchItemResponse, SearchResponse};
use super::{connection, ensure_active_member, parse_uuid, require_read};

/// Параметры строки запроса.
#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    /// Текст.
    pub q: Option<String>,
    /// `open`, `done` или `all`.
    pub status: Option<String>,
    /// Список.
    pub list_id: Option<String>,
    /// Исполнитель.
    pub assignee_user_id: Option<String>,
    /// Персональная выборка «мои задачи».
    pub mine_for: Option<String>,
    /// Тег.
    pub tag: Option<String>,
    /// Начало диапазона сроков.
    pub due_from: Option<String>,
    /// Конец диапазона сроков (исключающий).
    pub due_to: Option<String>,
    /// Размер страницы.
    pub limit: Option<String>,
    /// Курсор.
    pub cursor: Option<String>,
}

/// `GET /api/v1/search`.
pub async fn search(
    State(state): State<AppState>,
    auth: AuthContext,
    Query(query): Query<SearchQuery>,
) -> Result<Json<SearchResponse>, ApiError> {
    require_read(&state, &auth).await?;

    let status = match query.status.as_deref() {
        None | Some("open") => StatusQuery::Open,
        Some("done") => StatusQuery::Done,
        Some("all") => StatusQuery::All,
        Some(_) => {
            return Err(ApiError::validation(
                "status must be one of open, done or all",
            ));
        }
    };

    let limit = match query.limit.as_deref() {
        Some(value) => value
            .parse::<i64>()
            .map_err(|_| ApiError::validation("limit must be an integer"))?,
        None => DEFAULT_LIMIT,
    };

    let assignee_user_id = parse_uuid(query.assignee_user_id.as_deref(), "assignee_user_id")?;
    let mine_for = parse_uuid(query.mine_for.as_deref(), "mine_for")?;
    if mine_for.is_some() && assignee_user_id.is_some() {
        return Err(ApiError::validation(
            "mine_for and assignee_user_id cannot be combined",
        ));
    }

    let mut conn = connection(&state).await?;
    if let Some(uid) = mine_for {
        ensure_active_member(&mut conn, auth.household_id, uid, "mine_for").await?;
    }
    let household = households::get(&mut conn, auth.household_id).await?;
    let timezone = parse_timezone(&household.timezone)?;

    let assignee = match (mine_for, assignee_user_id) {
        (Some(_), _) => AssigneeFilter::Mine,
        (None, Some(uid)) => AssigneeFilter::User(uid),
        (None, None) => AssigneeFilter::Any,
    };
    let tags = query
        .tag
        .into_iter()
        .filter(|tag| !tag.trim().is_empty())
        .collect();

    let filters = SearchFilters {
        spec: FilterSpec {
            q: query.q,
            status,
            list_id: parse_uuid(query.list_id.as_deref(), "list_id")?,
            assignee,
            tags,
            // Даты разбираются в часовом поясе household, интервал полуоткрытый.
            due_from: parse_due_bound(query.due_from.as_deref(), DueBound::From, timezone)?,
            due_to: parse_due_bound(query.due_to.as_deref(), DueBound::To, timezone)?,
            ..FilterSpec::default()
        },
        viewer_user_id: mine_for,
        limit,
        cursor: query.cursor.as_deref().map(decode_cursor).transpose()?,
    };
    filters.validate()?;

    let (hits, next_cursor) = items::search(
        &mut conn,
        auth.household_id,
        &household.timezone,
        &household.timezone,
        Utc::now(),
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
