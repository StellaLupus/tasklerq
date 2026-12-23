//! REST API v1 для массовых операций (`/api/v1/items/bulk*`).

use axum::Json;
use axum::extract::{Path, State};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::domain::bulk::{BulkOperation, BulkTarget};
use crate::domain::models::ItemSource;
use crate::storage::repositories::{bulk, households};

use super::super::error::ApiError;
use super::super::router::AppState;
use super::dto::{ActorRequest, BulkRequest, BulkResponse, BulkUndoResponse};
use super::items::resolve_item_actor;
use super::{ApiJson, OptionalApiJson, WriteAuth, commit, connection, parse_uuid, transaction};

/// `POST /api/v1/items/bulk`.
pub async fn apply(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    ApiJson(body): ApiJson<BulkRequest>,
) -> Result<Json<BulkResponse>, ApiError> {
    let (target, viewer_user_id) = match (body.item_ids, body.filter, body.view_id) {
        (Some(ids), None, None) => (BulkTarget::ItemIds(ids), body.user_id),
        (None, Some(filter), None) => (
            BulkTarget::Filter {
                filter,
                user_id: body.user_id,
            },
            None,
        ),
        (None, None, Some(view_id)) => (
            BulkTarget::View {
                view_id,
                user_id: body.user_id,
            },
            None,
        ),
        _ => {
            return Err(ApiError::validation(
                "exactly one of item_ids, filter, or view_id must be specified",
            ));
        }
    };

    let operation = body.operation.into_domain()?;

    let response = if body.dry_run {
        let mut conn = connection(&state).await?;
        run_apply(
            &mut conn,
            &state,
            auth.household_id,
            body.source,
            body.actor_user_id,
            &target,
            viewer_user_id,
            &operation,
            true,
        )
        .await?
    } else {
        let mut tx = transaction(&state).await?;
        let response = run_apply(
            &mut tx,
            &state,
            auth.household_id,
            body.source,
            body.actor_user_id,
            &target,
            viewer_user_id,
            &operation,
            false,
        )
        .await?;
        commit(tx).await?;
        response
    };

    Ok(Json(response))
}

#[allow(clippy::too_many_arguments)]
async fn run_apply(
    conn: &mut PgConnection,
    state: &AppState,
    household_id: Uuid,
    source: Option<ItemSource>,
    actor_user_id: Option<Uuid>,
    target: &BulkTarget,
    viewer_user_id: Option<Uuid>,
    operation: &BulkOperation,
    dry_run: bool,
) -> Result<BulkResponse, ApiError> {
    let actor = resolve_item_actor(conn, household_id, source, actor_user_id).await?;
    let household = households::get(conn, household_id).await?;
    let result = bulk::apply(
        conn,
        household_id,
        &actor,
        target,
        viewer_user_id,
        operation,
        dry_run,
        &household.timezone,
        state.now(),
    )
    .await?;
    Ok(BulkResponse::from(result))
}

/// `POST /api/v1/items/bulk/{id}/undo`.
pub async fn undo(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    Path(raw_id): Path<String>,
    OptionalApiJson(body): OptionalApiJson<ActorRequest>,
) -> Result<Json<BulkUndoResponse>, ApiError> {
    let bulk_id = parse_uuid(Some(&raw_id), "id")?.expect("Some input yields Some UUID");

    let mut tx = transaction(&state).await?;
    let body = body.unwrap_or_default();
    let actor =
        resolve_item_actor(&mut tx, auth.household_id, body.source, body.actor_user_id).await?;
    let result = bulk::undo(&mut tx, auth.household_id, &actor, bulk_id, state.now()).await?;
    commit(tx).await?;

    Ok(Json(BulkUndoResponse::from(result)))
}
