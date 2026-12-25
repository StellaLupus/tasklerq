//! Участники household: настройки уведомлений.

use axum::Json;
use axum::extract::{Path, State};
use uuid::Uuid;

use crate::auth::tokens::AuthContext;
use crate::domain::error::DomainError;
use crate::domain::models::Field;
use crate::domain::settings::NotificationSettings;
use crate::jobs::delivery;
use crate::jobs::release::{self, SettingsSnapshot};
use crate::storage::repositories::{households, items, saved_views, users};

use super::super::error::ApiError;
use super::super::router::AppState;
use super::dto::UpdateMemberNotificationsRequest;
use super::{
    ApiJson, WriteAuth, commit, connection, database_error, parse_uuid, require_read, transaction,
};

fn parse_path_id(raw: &str) -> Result<Uuid, ApiError> {
    parse_uuid(Some(raw), "id").map(|id| id.expect("Some input yields Some UUID"))
}

/// Получить нормализованные настройки уведомлений участника.
pub async fn get_notifications(
    State(state): State<AppState>,
    auth: AuthContext,
    Path(member_id): Path<String>,
) -> Result<Json<NotificationSettings>, ApiError> {
    require_read(&state, &auth).await?;
    let member_id = parse_path_id(&member_id)?;

    let mut conn = connection(&state).await?;
    let user = users::get(&mut conn, auth.household_id, member_id).await?;
    Ok(Json(
        NotificationSettings::from_settings(&user.settings).normalized(),
    ))
}

/// Частично обновить настройки уведомлений участника.
///
/// Порядок проверок и блокировок:
/// 1. `WriteAuth` (`403` до разбора пути и тела);
/// 2. `parse_uuid` (`422`);
/// 3. `ApiJson` (`422` на неизвестные поля, опечатки enum и `null` в non-nullable полях);
/// 4. `delivery::recipient_lock` → проверка активного участника (`404` до `422` по полям тела);
/// 5. видимость и совместимость `digest_view_id` (`422`), сборка `NotificationSettingsUpdate` (`422`);
/// 6. `users::update_member_notifications` (`FOR UPDATE`) → `release::reconcile_settings_change`.
pub async fn update_notifications(
    State(state): State<AppState>,
    WriteAuth(auth): WriteAuth,
    Path(member_id): Path<String>,
    ApiJson(request): ApiJson<UpdateMemberNotificationsRequest>,
) -> Result<Json<NotificationSettings>, ApiError> {
    let member_id = parse_path_id(&member_id)?;
    let now = state.now();

    let mut tx = transaction(&state).await?;
    delivery::recipient_lock(&mut tx, member_id)
        .await
        .map_err(database_error)?;

    // 404 на чужого/удалённого/несуществующего участника возвращается до
    // бизнес-валидации тела (`digest_view_id`, диапазоны, конфликты).
    users::get(&mut tx, auth.household_id, member_id).await?;

    if let Field::Value(view_id) = request.digest_view_id {
        let view =
            match saved_views::get_visible(&mut tx, auth.household_id, view_id, Some(member_id))
                .await
            {
                Ok(view) => view,
                Err(DomainError::NotFound) => {
                    return Err(ApiError::validation(
                        "digest_view_id is not a visible saved view",
                    ));
                }
                Err(error) => return Err(error.into()),
            };
        if !items::is_digest_compatible_view(&mut tx, auth.household_id, &view.filter).await? {
            return Err(ApiError::validation(
                "digest_view_id is not compatible with digest",
            ));
        }
    }

    let update = request.into_update()?;
    let (before, after) =
        users::update_member_notifications(&mut tx, auth.household_id, member_id, update, now)
            .await?;
    let household = households::get(&mut tx, auth.household_id).await?;
    let before_snapshot = SettingsSnapshot::from_user(
        &before.settings,
        before.timezone.as_deref(),
        Some(&household.timezone),
    );
    let after_snapshot = SettingsSnapshot::from_user(
        &after.settings,
        after.timezone.as_deref(),
        Some(&household.timezone),
    );
    release::reconcile_settings_change(&mut tx, member_id, &before_snapshot, &after_snapshot, now)
        .await
        .map_err(database_error)?;

    commit(tx).await?;

    Ok(Json(
        NotificationSettings::from_settings(&after.settings).normalized(),
    ))
}
