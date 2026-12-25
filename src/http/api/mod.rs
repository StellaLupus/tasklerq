//! REST API v1.

pub mod auth;
pub mod bulk;
pub mod calendar;
pub mod capture;
pub mod captures;
pub mod dto;
pub mod household;
pub mod items;
pub mod lists;
pub mod members;
pub mod search;
pub mod shopping;
pub mod snapshot;
pub mod views;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, JsonRejection};
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, patch, post, put};
use chrono::Utc;
use serde::de::DeserializeOwned;
use sqlx::postgres::Postgres;
use sqlx::{PgConnection, Transaction};
use uuid::Uuid;

use crate::auth::tokens::AuthContext;
use crate::domain::error::DomainError;
use crate::domain::models::{Actor, ActorType, ItemSource, User, UserRole};
use crate::storage::repositories::users;

use super::error::ApiError;
use super::router::AppState;

/// Собрать маршруты `/api/v1`.
pub fn router(state: &AppState) -> Router<AppState> {
    let mut router = Router::new()
        .route("/household", get(household::get))
        .route(
            "/members/{id}/notifications",
            get(members::get_notifications).patch(members::update_notifications),
        )
        .route("/lists", get(lists::list).post(lists::create))
        .route("/lists/{id}", patch(lists::update).delete(lists::delete))
        .route("/lists/{id}/items", get(items::list).post(items::create))
        .route("/items/bulk", post(bulk::apply))
        .route("/items/bulk/{id}/undo", post(bulk::undo))
        .route(
            "/items/{id}",
            get(items::get).patch(items::update).delete(items::delete),
        )
        .route("/items/{id}/complete", post(items::complete))
        .route("/items/{id}/reopen", post(items::reopen))
        .route("/items/{id}/undo", post(items::undo))
        .route("/search", get(search::search))
        .route("/views", get(views::list).post(views::create))
        .route(
            "/views/{id}",
            get(views::get).patch(views::update).delete(views::delete),
        )
        .route("/views/{id}/items", get(views::items))
        .route("/calendar", get(calendar::calendar))
        .route("/snapshot", get(snapshot::snapshot))
        .route(
            "/shopping/categories",
            get(shopping::list_categories).post(shopping::create_category),
        )
        .route(
            "/shopping/categories/order",
            put(shopping::reorder_categories),
        )
        .route(
            "/shopping/categories/{id}",
            patch(shopping::update_category).delete(shopping::delete_category),
        )
        .route(
            "/shopping/stores",
            get(shopping::list_stores).post(shopping::create_store),
        )
        .route(
            "/shopping/stores/{id}",
            patch(shopping::update_store).delete(shopping::delete_store),
        )
        .route(
            "/shopping/stores/{id}/order",
            put(shopping::set_store_order),
        );
    // Выключенный capture выглядит как отсутствующий маршрут: 404 в общем
    // конверте, без вызова LLM и без разбора тела.
    if state
        .capture
        .as_ref()
        .is_some_and(|capture| capture.config.enabled)
    {
        router = router.route(
            "/capture",
            post(capture::capture).layer(DefaultBodyLimit::max(capture::BODY_LIMIT_BYTES)),
        );
        router = router
            .route(
                "/captures/undo-last",
                post(captures::undo_last).layer(DefaultBodyLimit::max(capture::BODY_LIMIT_BYTES)),
            )
            .route("/captures/{id}/confirm", post(captures::confirm))
            .route("/captures/{id}/cancel", post(captures::cancel))
            .route("/captures/{id}/undo", post(captures::undo));
    }
    router
}

/// Проверить scope и записать отказ в журнал безопасности.
///
/// Отказ не меняет ответ: клиент получает тот же `403`, запись идёт отдельной
/// короткой операцией и её ошибка не влияет на запрос.
pub async fn require_scope(
    state: &AppState,
    auth: &AuthContext,
    scope: &'static str,
) -> Result<(), ApiError> {
    if auth.require_scope(scope).is_ok() {
        return Ok(());
    }

    state
        .audit
        .api_auth_failed(
            "missing_scope",
            auth.route.as_deref().unwrap_or("unmatched"),
            Some((auth.token_id, auth.household_id)),
            Utc::now(),
        )
        .await;
    Err(ApiError::forbidden(format!(
        "Token is missing scope {scope}"
    )))
}

/// Проверить scope на чтение.
pub async fn require_read(state: &AppState, auth: &AuthContext) -> Result<(), ApiError> {
    require_scope(state, auth, "ha:read").await
}

/// Проверить scope на запись.
pub async fn require_write(state: &AppState, auth: &AuthContext) -> Result<(), ApiError> {
    require_scope(state, auth, "ha:write").await
}

/// Проверить scope на внешний capture.
pub async fn require_capture(state: &AppState, auth: &AuthContext) -> Result<(), ApiError> {
    require_scope(state, auth, "capture:write").await
}

/// Получить соединение из пула.
pub async fn connection(
    state: &AppState,
) -> Result<sqlx::pool::PoolConnection<Postgres>, ApiError> {
    state.pool.acquire().await.map_err(database_error)
}

/// Начать транзакцию.
pub async fn transaction(state: &AppState) -> Result<Transaction<'static, Postgres>, ApiError> {
    state.pool.begin().await.map_err(database_error)
}

/// Зафиксировать транзакцию.
pub async fn commit(transaction: Transaction<'static, Postgres>) -> Result<(), ApiError> {
    transaction.commit().await.map_err(database_error)
}

/// Проверить, что `user_id` — активный участник текущего household, и вернуть
/// его профиль.
///
/// Несуществующий, удалённый или чужой участник дают одинаковый `422`, не
/// раскрывая существование пользователя в другом household.
pub async fn ensure_active_member_user(
    conn: &mut PgConnection,
    household_id: Uuid,
    user_id: Uuid,
    field: &str,
) -> Result<User, ApiError> {
    match users::get(conn, household_id, user_id).await {
        Ok(user) => Ok(user),
        Err(DomainError::NotFound) => Err(ApiError::validation(format!(
            "{field} is not an active household member"
        ))),
        Err(error) => Err(error.into()),
    }
}

/// Проверить, что `user_id` — активный участник текущего household.
///
/// Несуществующий, удалённый или чужой участник дают одинаковый `422`, не
/// раскрывая существование пользователя в другом household.
pub async fn ensure_active_member(
    conn: &mut PgConnection,
    household_id: Uuid,
    user_id: Uuid,
    field: &str,
) -> Result<Uuid, ApiError> {
    ensure_active_member_user(conn, household_id, user_id, field)
        .await
        .map(|_| user_id)
}

/// Авторизация операций записи (`ha:write`): токен и scope проверяются до
/// разбора тела (`ApiJson`).
pub struct WriteAuth(pub AuthContext);

impl FromRequestParts<AppState> for WriteAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let auth =
            <AuthContext as FromRequestParts<AppState>>::from_request_parts(parts, state).await?;
        require_write(state, &auth).await?;
        Ok(Self(auth))
    }
}

/// JSON-тело с ошибкой в общем конверте API.
pub struct ApiJson<T>(pub T);

impl<T, S> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(request, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(json_error)
    }
}

fn json_error(rejection: JsonRejection) -> ApiError {
    match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => ApiError::payload_too_large("Request body is too large"),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => {
            ApiError::unsupported_media_type("Content-Type must be application/json")
        }
        _ => ApiError::validation("Invalid request body"),
    }
}

/// Разобрать опциональный UUID из строкового параметра запроса.
pub fn parse_uuid(value: Option<&str>, field: &str) -> Result<Option<Uuid>, ApiError> {
    value
        .map(|value| {
            Uuid::parse_str(value)
                .map_err(|_| ApiError::validation(format!("{field} must be a UUID")))
        })
        .transpose()
}

/// Опциональное JSON-тело с ошибками в общем конверте API.
///
/// Пустое или состоящее только из ASCII-пробелов тело возвращает `Ok(None)`
/// независимо от `Content-Type`. Непустое тело требует `application/json` или
/// `application/*+json` (`415`) и валидного JSON (`422`); превышение лимита
/// тела возвращает `413`.
pub struct OptionalApiJson<T>(pub Option<T>);

impl<T, S> FromRequest<S> for OptionalApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let is_json = is_json_content_type(request.headers());
        let bytes = Bytes::from_request(request, state)
            .await
            .map_err(bytes_error)?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self(None));
        }
        if !is_json {
            return Err(ApiError::unsupported_media_type(
                "Content-Type must be application/json",
            ));
        }
        serde_json::from_slice::<T>(&bytes)
            .map(|value| Self(Some(value)))
            .map_err(|_| ApiError::validation("Invalid request body"))
    }
}

fn bytes_error(rejection: BytesRejection) -> ApiError {
    match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => ApiError::payload_too_large("Request body is too large"),
        _ => ApiError::validation("Invalid request body"),
    }
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    let Some(raw) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let essence = raw.split(';').next().unwrap_or("").trim();
    if essence.eq_ignore_ascii_case("application/json") {
        return true;
    }
    let Some((kind, subtype)) = essence.split_once('/') else {
        return false;
    };
    if !kind.eq_ignore_ascii_case("application") {
        return false;
    }
    let bytes = subtype.as_bytes();
    let Some(prefix_len) = bytes.len().checked_sub(5) else {
        return false;
    };
    let (prefix, suffix) = bytes.split_at(prefix_len);
    !prefix.is_empty()
        && suffix.eq_ignore_ascii_case(b"+json")
        && prefix.iter().copied().all(is_http_tchar)
}

fn is_http_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// Актор внешнего API с опциональной атрибуцией участника.
pub fn integration_actor_for(source: ItemSource, user_id: Option<Uuid>) -> Actor {
    let actor_type = match source {
        ItemSource::HaVoice => ActorType::Voice,
        _ => ActorType::HomeAssistant,
    };
    Actor {
        user_id,
        role: Some(UserRole::Owner),
        actor_type,
    }
}

/// Актор внешнего API. Доверенный токен действует от имени интеграции, но
/// владелец нужен для операций со списками.
pub fn integration_actor(source: ItemSource) -> Actor {
    integration_actor_for(source, None)
}

pub(super) fn database_error(error: sqlx::Error) -> ApiError {
    tracing::error!(error = %error, "database operation failed");
    ApiError::internal("Database error")
}
