//! REST API категорий и магазинов покупок (`/api/v1/shopping/*`).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use uuid::Uuid;

use crate::auth::tokens::AuthContext;
use crate::storage::repositories::shopping;

use super::super::error::ApiError;
use super::super::router::AppState;
use super::dto::{
    CreateShoppingCategoryRequest, CreateShoppingStoreRequest, ReorderShoppingCategoriesRequest,
    SetStoreOrderRequest, ShoppingCategoriesResponse, ShoppingCategoryResponse,
    ShoppingStoreResponse, ShoppingStoresResponse, UpdateShoppingCategoryRequest,
    UpdateShoppingStoreRequest,
};
use super::{ApiJson, WriteAuth, commit, connection, parse_uuid, require_read, transaction};

fn parse_id(raw: &str) -> Result<Uuid, ApiError> {
    parse_uuid(Some(raw), "id").map(|id| id.expect("Some input yields Some UUID"))
}

/// `GET /api/v1/shopping/categories`.
pub async fn list_categories(
    State(state): State<AppState>,
    auth: AuthContext,
) -> Result<Json<ShoppingCategoriesResponse>, ApiError> {
    require_read(&state, &auth).await?;
    let mut conn = connection(&state).await?;
    let categories = shopping::list_categories(&mut conn, auth.household_id).await?;
    Ok(Json(ShoppingCategoriesResponse {
        categories: categories
            .into_iter()
            .map(ShoppingCategoryResponse::from)
            .collect(),
    }))
}

/// `POST /api/v1/shopping/categories`.
pub async fn create_category(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    ApiJson(body): ApiJson<CreateShoppingCategoryRequest>,
) -> Result<(StatusCode, Json<ShoppingCategoryResponse>), ApiError> {
    let mut tx = transaction(&state).await?;
    let category =
        shopping::create_category(&mut tx, auth.household_id, &body.name, state.now()).await?;
    commit(tx).await?;
    Ok((
        StatusCode::CREATED,
        Json(ShoppingCategoryResponse::from(category)),
    ))
}

/// `PATCH /api/v1/shopping/categories/{id}`.
pub async fn update_category(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<UpdateShoppingCategoryRequest>,
) -> Result<Json<ShoppingCategoryResponse>, ApiError> {
    let category_id = parse_id(&id)?;
    let mut tx = transaction(&state).await?;
    let category = shopping::rename_category(
        &mut tx,
        auth.household_id,
        category_id,
        &body.name,
        state.now(),
    )
    .await?;
    commit(tx).await?;
    Ok(Json(ShoppingCategoryResponse::from(category)))
}

/// `DELETE /api/v1/shopping/categories/{id}`.
pub async fn delete_category(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let category_id = parse_id(&id)?;
    let mut tx = transaction(&state).await?;
    shopping::delete_category(&mut tx, auth.household_id, category_id, state.now()).await?;
    commit(tx).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/v1/shopping/categories/order`.
pub async fn reorder_categories(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    ApiJson(body): ApiJson<ReorderShoppingCategoriesRequest>,
) -> Result<Json<ShoppingCategoriesResponse>, ApiError> {
    let mut tx = transaction(&state).await?;
    let categories =
        shopping::reorder_categories(&mut tx, auth.household_id, &body.category_ids, state.now())
            .await?;
    commit(tx).await?;
    Ok(Json(ShoppingCategoriesResponse {
        categories: categories
            .into_iter()
            .map(ShoppingCategoryResponse::from)
            .collect(),
    }))
}

/// `GET /api/v1/shopping/stores`.
pub async fn list_stores(
    State(state): State<AppState>,
    auth: AuthContext,
) -> Result<Json<ShoppingStoresResponse>, ApiError> {
    require_read(&state, &auth).await?;
    let mut conn = connection(&state).await?;
    let stores = shopping::list_stores(&mut conn, auth.household_id).await?;
    Ok(Json(ShoppingStoresResponse {
        stores: stores
            .into_iter()
            .map(ShoppingStoreResponse::from)
            .collect(),
    }))
}

/// `POST /api/v1/shopping/stores`.
pub async fn create_store(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    ApiJson(body): ApiJson<CreateShoppingStoreRequest>,
) -> Result<(StatusCode, Json<ShoppingStoreResponse>), ApiError> {
    let mut tx = transaction(&state).await?;
    let store = shopping::create_store(&mut tx, auth.household_id, &body.name, state.now()).await?;
    commit(tx).await?;
    Ok((
        StatusCode::CREATED,
        Json(ShoppingStoreResponse::from(store)),
    ))
}

/// `PATCH /api/v1/shopping/stores/{id}`.
pub async fn update_store(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<UpdateShoppingStoreRequest>,
) -> Result<Json<ShoppingStoreResponse>, ApiError> {
    let store_id = parse_id(&id)?;
    let mut tx = transaction(&state).await?;
    let store = shopping::rename_store(
        &mut tx,
        auth.household_id,
        store_id,
        &body.name,
        state.now(),
    )
    .await?;
    commit(tx).await?;
    Ok(Json(ShoppingStoreResponse::from(store)))
}

/// `DELETE /api/v1/shopping/stores/{id}`.
pub async fn delete_store(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let store_id = parse_id(&id)?;
    let mut tx = transaction(&state).await?;
    shopping::delete_store(&mut tx, auth.household_id, store_id).await?;
    commit(tx).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/v1/shopping/stores/{id}/order`.
pub async fn set_store_order(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<SetStoreOrderRequest>,
) -> Result<Json<ShoppingStoreResponse>, ApiError> {
    let store_id = parse_id(&id)?;
    let mut tx = transaction(&state).await?;
    let store = shopping::set_store_order(
        &mut tx,
        auth.household_id,
        store_id,
        &body.category_ids,
        state.now(),
    )
    .await?;
    commit(tx).await?;
    Ok(Json(ShoppingStoreResponse::from(store)))
}
