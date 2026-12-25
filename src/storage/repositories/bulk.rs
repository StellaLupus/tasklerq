//! Движок массовых операций (`bulk::apply`) и батчевого отката (`bulk::undo`).

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use serde_json::{Value, json};
use sqlx::{FromRow, PgConnection};
use uuid::Uuid;

use crate::domain::bulk::{
    BulkDuePreset, BulkEntry, BulkOperation, BulkReschedule, BulkResult, BulkSkipReason,
    BulkSkipped, BulkTarget, BulkUndoResult, MAX_BULK_ITEMS, normalize_item_ids,
};
use crate::domain::error::DomainError;
use crate::domain::models::{
    Actor, ActorType, Field, Item, ItemPatch, ItemStatus, List, ListKind, UserRole,
};
use crate::domain::recurrence::{Due, parse_timezone, resolve_local};

use super::{events, items, lists, saved_views, shopping, users};

/// Машиночитаемая причина конфликта: массовая операция уже отменена.
pub const ALREADY_UNDONE: &str = "already_undone";

/// Уникальные пары `(list_id, kind)` для видимых (неудалённых и неархивных)
/// элементов из `item_ids` без гидрации тегов и подзадач.
pub async fn distinct_list_kinds_for_ids(
    conn: &mut PgConnection,
    household_id: Uuid,
    item_ids: &[Uuid],
) -> Result<Vec<(Uuid, ListKind)>, DomainError> {
    if item_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, (Uuid, ListKind)>(
        "SELECT DISTINCT i.list_id, l.kind
         FROM items i
         JOIN lists l ON l.id = i.list_id
         WHERE i.household_id = $1
           AND i.id = ANY($2)
           AND i.deleted_at IS NULL
           AND l.deleted_at IS NULL
           AND NOT l.is_archived",
    )
    .bind(household_id)
    .bind(item_ids)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows)
}

/// Есть ли среди видимых (неудалённых и неархивных) элементов из `item_ids`
/// хотя бы один повторяющийся элемент.
pub async fn any_recurring_in_ids(
    conn: &mut PgConnection,
    household_id: Uuid,
    item_ids: &[Uuid],
) -> Result<bool, DomainError> {
    if item_ids.is_empty() {
        return Ok(false);
    }
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM items i
             JOIN lists l ON l.id = i.list_id
             WHERE i.household_id = $1
               AND i.id = ANY($2)
               AND i.deleted_at IS NULL
               AND l.deleted_at IS NULL
               AND NOT l.is_archived
               AND i.recurrence_freq IS NOT NULL
               AND i.recurrence_anchor_date IS NOT NULL
         )",
    )
    .bind(household_id)
    .bind(item_ids)
    .fetch_one(&mut *conn)
    .await?;
    Ok(exists)
}

/// План применения операции к одному элементу, общий для `dry_run = true` и `false`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlannedAction {
    MoveList { target_list_id: Uuid },
    Assign { assignee_user_id: Option<Uuid> },
    ClearDue { has_due_at: bool },
    RescheduleDue(Due),
    Delete,
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClassifyOutcome {
    Apply(PlannedAction),
    Skip(BulkSkipReason),
}

#[derive(Debug, FromRow)]
#[allow(dead_code)]
struct BulkOperationRow {
    id: Uuid,
    household_id: Uuid,
    actor_user_id: Option<Uuid>,
    actor_type: ActorType,
    operation: String,
    entries: Value,
    created_at: DateTime<Utc>,
    undone_at: Option<DateTime<Utc>>,
}

/// Применить массовую операцию над 1–100 элементами в текущей транзакции.
///
/// `viewer_user_id` задаёт участника для [`BulkTarget::ItemIds`] (личный
/// часовой пояс и валидация активного участника). Для [`BulkTarget::Filter`] и
/// [`BulkTarget::View`] участник берётся из `target.user_id`; если одновременно
/// передан другой `viewer_user_id`, возвращается [`DomainError::Validation`].
#[allow(clippy::too_many_arguments)]
pub async fn apply(
    conn: &mut PgConnection,
    household_id: Uuid,
    actor: &Actor,
    target: &BulkTarget,
    viewer_user_id: Option<Uuid>,
    operation: &BulkOperation,
    dry_run: bool,
    household_timezone: &str,
    now: DateTime<Utc>,
) -> Result<BulkResult, DomainError> {
    // 1. Валидация часового пояса household и `effective_user_id` для всех 3 целей.
    parse_timezone(household_timezone)?;
    let effective_user_id = resolve_effective_user_id(target, viewer_user_id)?;

    let viewer_tz_str = match effective_user_id {
        Some(uid) => match users::get(conn, household_id, uid).await {
            Ok(user) => user
                .timezone
                .unwrap_or_else(|| household_timezone.to_owned()),
            Err(DomainError::NotFound) => {
                return Err(DomainError::Validation(
                    "user_id is not an active household member".into(),
                ));
            }
            Err(error) => return Err(error),
        },
        None => household_timezone.to_owned(),
    };
    let viewer_tz = parse_timezone(&viewer_tz_str)?;

    // 2. Глобальная предвалидация операции до разрешения цели и цикла по элементам.
    let target_list = match operation {
        BulkOperation::MoveList { list_id } => {
            match lists::get_visible(conn, household_id, *list_id).await {
                Ok(list) => Some(list),
                Err(DomainError::NotFound) => {
                    return Err(DomainError::Validation(
                        "target list is not found or archived".into(),
                    ));
                }
                Err(error) => return Err(error),
            }
        }
        BulkOperation::Assign {
            assignee_user_id: Some(uid),
        } => {
            match users::get(conn, household_id, *uid).await {
                Ok(_) => {}
                Err(DomainError::NotFound) => {
                    return Err(DomainError::Validation(
                        "assignee_user_id is not an active household member".into(),
                    ));
                }
                Err(error) => return Err(error),
            }
            None
        }
        _ => None,
    };

    // 3. Разрешение цели в отсортированный дедуплицированный список UUID.
    let mut item_ids = match target {
        BulkTarget::ItemIds(raw) => normalize_item_ids(raw)?,
        BulkTarget::Filter { filter, .. } => {
            items::matching_ids(
                conn,
                household_id,
                &viewer_tz_str,
                household_timezone,
                now,
                filter,
                effective_user_id,
                MAX_BULK_ITEMS,
            )
            .await?
        }
        BulkTarget::View { view_id, .. } => {
            // Строгий порядок: чужой personal-вид даёт 404 ДО проверки `mine` 422.
            let view =
                saved_views::get_visible(conn, household_id, *view_id, effective_user_id).await?;
            items::matching_ids(
                conn,
                household_id,
                &viewer_tz_str,
                household_timezone,
                now,
                &view.filter,
                effective_user_id,
                MAX_BULK_ITEMS,
            )
            .await?
        }
    };
    item_ids.sort_unstable();
    item_ids.dedup();

    // 4. Поэлементная классификация и (при `!dry_run`) применение в порядке `item_id ASC`.
    let mut applied_ids = Vec::new();
    let mut entries = Vec::new();
    let mut skipped = Vec::new();

    for item_id in item_ids {
        // При `dry_run = false` блокируется строго строка `items` (`FOR UPDATE`),
        // без блокировки `lists`.
        let Some(item) = items::load_for_bulk(conn, household_id, item_id, false, !dry_run).await?
        else {
            skipped.push(BulkSkipped {
                item_id,
                reason: BulkSkipReason::NotFound,
            });
            continue;
        };

        let item_list = match lists::get_visible(conn, household_id, item.list_id).await {
            Ok(list) => list,
            Err(DomainError::NotFound) => {
                skipped.push(BulkSkipped {
                    item_id,
                    reason: BulkSkipReason::NotFound,
                });
                continue;
            }
            Err(error) => return Err(error),
        };

        let outcome = classify_item(
            &item,
            &item_list,
            operation,
            target_list.as_ref(),
            actor,
            viewer_tz,
            now,
        )?;

        match outcome {
            ClassifyOutcome::Skip(reason) => {
                skipped.push(BulkSkipped { item_id, reason });
            }
            ClassifyOutcome::Apply(action) => {
                if dry_run {
                    applied_ids.push(item_id);
                    continue;
                }

                let event_id = execute_action(
                    conn,
                    household_id,
                    actor,
                    &item,
                    action,
                    household_timezone,
                    now,
                )
                .await?;

                match event_id {
                    Some(event_id) => {
                        applied_ids.push(item_id);
                        entries.push(BulkEntry { item_id, event_id });
                    }
                    None => {
                        skipped.push(BulkSkipped {
                            item_id,
                            reason: BulkSkipReason::Unchanged,
                        });
                    }
                }
            }
        }
    }

    // 5. Сохранение записи `bulk_operations` только при `!dry_run && !entries.is_empty()`.
    let bulk_operation_id = if !dry_run && !entries.is_empty() {
        let op_id = Uuid::now_v7();
        let entries_json = serde_json::to_value(&entries)
            .map_err(|error| DomainError::Validation(error.to_string()))?;
        sqlx::query(
            "INSERT INTO bulk_operations (
                 id, household_id, actor_user_id, actor_type, operation, entries, created_at
             )
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(op_id)
        .bind(household_id)
        .bind(actor.user_id)
        .bind(actor.actor_type)
        .bind(operation.as_db_str())
        .bind(entries_json)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        Some(op_id)
    } else {
        None
    };

    Ok(BulkResult {
        bulk_operation_id,
        applied_count: applied_ids.len(),
        applied_ids,
        skipped,
    })
}

/// Отменить массовую операцию в пределах `UNDO_WINDOW_MINUTES` (10 минут).
///
/// Выполняет частичный откат: восстанавливает только элементы, чьё последнее
/// событие совпадает с `entry.event_id` и чья `version` не менялась скрытно
/// (за исключением узкого случая `members::detach` для уже удалённой строки).
/// Помечает `undone_at` только при `undone_count > 0`.
pub async fn undo(
    conn: &mut PgConnection,
    household_id: Uuid,
    actor: &Actor,
    bulk_id: Uuid,
    now: DateTime<Utc>,
) -> Result<BulkUndoResult, DomainError> {
    let row = sqlx::query_as::<_, BulkOperationRow>(
        "SELECT id, household_id, actor_user_id, actor_type, operation, entries,
                created_at, undone_at
         FROM bulk_operations
         WHERE id = $1 AND household_id = $2
         FOR UPDATE",
    )
    .bind(bulk_id)
    .bind(household_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(DomainError::NotFound)?;

    if let Some(uid) = actor.user_id {
        let role = actor.role.unwrap_or(UserRole::Member);
        if !items::can_undo(row.actor_user_id, uid, role) {
            return Err(DomainError::Forbidden(
                "only the actor or the household owner can undo this bulk operation".into(),
            ));
        }
    }

    if row.undone_at.is_some() {
        return Err(DomainError::conflict_with(
            "bulk operation has already been undone",
            json!({ "reason": ALREADY_UNDONE }),
        ));
    }

    if now - row.created_at > Duration::minutes(items::UNDO_WINDOW_MINUTES) {
        return Err(DomainError::conflict_with(
            "undo window has expired",
            json!({ "reason": items::UNDO_WINDOW_EXPIRED }),
        ));
    }

    let mut entries: Vec<BulkEntry> = serde_json::from_value(row.entries)
        .map_err(|_| DomainError::conflict("stored bulk operation entries are invalid"))?;
    entries.sort_unstable_by_key(|entry| entry.item_id);

    let event_ids: Vec<Uuid> = entries.iter().map(|entry| entry.event_id).collect();
    if !event_ids.is_empty() {
        let raw_category_ids: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT payload->'before'->>'category_id'
             FROM item_events
             WHERE household_id = $1 AND id = ANY($2)",
        )
        .bind(household_id)
        .bind(&event_ids)
        .fetch_all(&mut *conn)
        .await?;
        let category_ids: Vec<Uuid> = raw_category_ids
            .into_iter()
            .flatten()
            .filter_map(|raw| Uuid::parse_str(&raw).ok())
            .collect();
        shopping::lock_categories_for_share(conn, household_id, &category_ids).await?;
    }

    let mut undone_ids = Vec::new();
    let mut skipped = Vec::new();

    for entry in entries {
        let Some(current) =
            items::load_for_bulk(conn, household_id, entry.item_id, true, true).await?
        else {
            skipped.push(BulkSkipped {
                item_id: entry.item_id,
                reason: BulkSkipReason::NotFound,
            });
            continue;
        };

        let Some(latest) = events::latest(conn, household_id, entry.item_id).await? else {
            skipped.push(BulkSkipped {
                item_id: entry.item_id,
                reason: BulkSkipReason::ModifiedAfter,
            });
            continue;
        };

        if latest.undo_of == Some(entry.event_id) {
            skipped.push(BulkSkipped {
                item_id: entry.item_id,
                reason: BulkSkipReason::AlreadyUndone,
            });
            continue;
        }
        if latest.id != entry.event_id || latest.undo_of.is_some() {
            skipped.push(BulkSkipped {
                item_id: entry.item_id,
                reason: BulkSkipReason::ModifiedAfter,
            });
            continue;
        }

        let Some(after) = latest
            .payload
            .get("after")
            .and_then(|value| serde_json::from_value::<Item>(value.clone()).ok())
        else {
            skipped.push(BulkSkipped {
                item_id: entry.item_id,
                reason: BulkSkipReason::ModifiedAfter,
            });
            continue;
        };

        if after.version != current.version {
            let detached_deleted_item = if after.deleted_at.is_some()
                && current.deleted_at.is_some()
                && current.version == after.version + 1
                && current.assignee_user_id.is_none()
                && let Some(prev_assignee) = after.assignee_user_id
            {
                match users::get(conn, household_id, prev_assignee).await {
                    Ok(_) => false,
                    Err(DomainError::NotFound) => true,
                    Err(error) => return Err(error),
                }
            } else {
                false
            };

            if !detached_deleted_item {
                skipped.push(BulkSkipped {
                    item_id: entry.item_id,
                    reason: BulkSkipReason::ModifiedAfter,
                });
                continue;
            }
        }

        let Some(before) = latest
            .payload
            .get("before")
            .and_then(|value| serde_json::from_value::<Item>(value.clone()).ok())
        else {
            skipped.push(BulkSkipped {
                item_id: entry.item_id,
                reason: BulkSkipReason::ModifiedAfter,
            });
            continue;
        };

        match lists::get_visible(conn, household_id, before.list_id).await {
            Ok(_) => {}
            Err(DomainError::NotFound) => {
                skipped.push(BulkSkipped {
                    item_id: entry.item_id,
                    reason: BulkSkipReason::ListUnavailable,
                });
                continue;
            }
            Err(error) => return Err(error),
        }

        items::restore_from_snapshot(
            conn,
            household_id,
            actor,
            entry.item_id,
            &current,
            before,
            entry.event_id,
            true,
            now,
        )
        .await?;
        undone_ids.push(entry.item_id);
    }

    if !undone_ids.is_empty() {
        sqlx::query("UPDATE bulk_operations SET undone_at = $2 WHERE id = $1")
            .bind(row.id)
            .bind(now)
            .execute(&mut *conn)
            .await?;
    }

    Ok(BulkUndoResult {
        bulk_operation_id: row.id,
        undone_count: undone_ids.len(),
        undone_ids,
        skipped,
    })
}

fn resolve_effective_user_id(
    target: &BulkTarget,
    viewer_user_id: Option<Uuid>,
) -> Result<Option<Uuid>, DomainError> {
    match target {
        BulkTarget::ItemIds(_) => Ok(viewer_user_id),
        BulkTarget::Filter { user_id, .. } | BulkTarget::View { user_id, .. } => {
            if let (Some(viewer), Some(target_user)) = (viewer_user_id, *user_id)
                && viewer != target_user
            {
                return Err(DomainError::Validation(
                    "viewer_user_id does not match target user_id".into(),
                ));
            }
            Ok((*user_id).or(viewer_user_id))
        }
    }
}

fn classify_item(
    item: &Item,
    item_list: &List,
    operation: &BulkOperation,
    target_list: Option<&List>,
    actor: &Actor,
    viewer_tz: Tz,
    now: DateTime<Utc>,
) -> Result<ClassifyOutcome, DomainError> {
    match operation {
        BulkOperation::MoveList { .. } => {
            let target = target_list.expect("MoveList target list is pre-validated");
            if item_list.kind != target.kind {
                return Ok(ClassifyOutcome::Skip(BulkSkipReason::WrongKind));
            }
            if item.list_id == target.id {
                return Ok(ClassifyOutcome::Skip(BulkSkipReason::Unchanged));
            }
            Ok(ClassifyOutcome::Apply(PlannedAction::MoveList {
                target_list_id: target.id,
            }))
        }
        BulkOperation::Assign { assignee_user_id } => {
            if matches!(item_list.kind, ListKind::Shopping | ListKind::Checklist) {
                return Ok(ClassifyOutcome::Skip(BulkSkipReason::UnsupportedForKind));
            }
            if item.status == ItemStatus::Done {
                return Ok(ClassifyOutcome::Skip(BulkSkipReason::AlreadyDone));
            }
            if item.assignee_user_id == *assignee_user_id {
                return Ok(ClassifyOutcome::Skip(BulkSkipReason::Unchanged));
            }
            Ok(ClassifyOutcome::Apply(PlannedAction::Assign {
                assignee_user_id: *assignee_user_id,
            }))
        }
        BulkOperation::Reschedule(spec) => {
            if matches!(item_list.kind, ListKind::Shopping | ListKind::Checklist) {
                return Ok(ClassifyOutcome::Skip(BulkSkipReason::UnsupportedForKind));
            }
            if item.status == ItemStatus::Done {
                return Ok(ClassifyOutcome::Skip(BulkSkipReason::AlreadyDone));
            }

            match spec {
                BulkReschedule::Preset(BulkDuePreset::Clear) => {
                    if item_list.kind == ListKind::Events {
                        return Ok(ClassifyOutcome::Skip(BulkSkipReason::UnsupportedForEvents));
                    }
                    if item.recurrence.is_some() {
                        return Ok(ClassifyOutcome::Skip(
                            BulkSkipReason::UnsupportedForRecurrence,
                        ));
                    }
                    if item.due_at.is_none() && item.due_date.is_none() {
                        return Ok(ClassifyOutcome::Skip(BulkSkipReason::Unchanged));
                    }
                    Ok(ClassifyOutcome::Apply(PlannedAction::ClearDue {
                        has_due_at: item.due_at.is_some(),
                    }))
                }
                BulkReschedule::Preset(
                    preset @ (BulkDuePreset::Today
                    | BulkDuePreset::Tomorrow
                    | BulkDuePreset::NextWeek),
                ) => {
                    let today = now.with_timezone(&viewer_tz).date_naive();
                    let current_local_date = item
                        .due_at
                        .map(|dt| dt.with_timezone(&viewer_tz).date_naive())
                        .or(item.due_date);
                    let target_date = match preset {
                        BulkDuePreset::Today => today,
                        BulkDuePreset::Tomorrow => today + Duration::days(1),
                        BulkDuePreset::NextWeek => {
                            current_local_date.map_or(today, |d| d.max(today)) + Duration::days(7)
                        }
                        BulkDuePreset::Clear => unreachable!("handled above"),
                    };

                    if let Some(at) = item.due_at {
                        let local_time = at.with_timezone(&viewer_tz).time();
                        let new_at = resolve_local(viewer_tz, target_date, local_time)?;
                        if item.due_at == Some(new_at) && item.due_date.is_none() {
                            return Ok(ClassifyOutcome::Skip(BulkSkipReason::Unchanged));
                        }
                        Ok(ClassifyOutcome::Apply(PlannedAction::RescheduleDue(
                            Due::Timed(new_at),
                        )))
                    } else {
                        if item.due_date == Some(target_date) && item.due_at.is_none() {
                            return Ok(ClassifyOutcome::Skip(BulkSkipReason::Unchanged));
                        }
                        Ok(ClassifyOutcome::Apply(PlannedAction::RescheduleDue(
                            Due::AllDay(target_date),
                        )))
                    }
                }
                BulkReschedule::DueAt(dt) => {
                    if item_list.kind == ListKind::Events && item.due_at.is_none() {
                        return Ok(ClassifyOutcome::Skip(BulkSkipReason::IncompatibleDueKind));
                    }
                    if item.due_at == Some(*dt) && item.due_date.is_none() {
                        return Ok(ClassifyOutcome::Skip(BulkSkipReason::Unchanged));
                    }
                    Ok(ClassifyOutcome::Apply(PlannedAction::RescheduleDue(
                        Due::Timed(*dt),
                    )))
                }
                BulkReschedule::DueDate(date) => {
                    if item_list.kind == ListKind::Events && item.due_date.is_none() {
                        return Ok(ClassifyOutcome::Skip(BulkSkipReason::IncompatibleDueKind));
                    }
                    if item.due_date == Some(*date) && item.due_at.is_none() {
                        return Ok(ClassifyOutcome::Skip(BulkSkipReason::Unchanged));
                    }
                    Ok(ClassifyOutcome::Apply(PlannedAction::RescheduleDue(
                        Due::AllDay(*date),
                    )))
                }
            }
        }
        BulkOperation::Delete => match items::ensure_can_modify(actor, item.created_by_user_id) {
            Ok(()) => Ok(ClassifyOutcome::Apply(PlannedAction::Delete)),
            Err(DomainError::Forbidden(_)) => Ok(ClassifyOutcome::Skip(BulkSkipReason::Forbidden)),
            Err(error) => Err(error),
        },
        BulkOperation::Complete => {
            if item_list.kind == ListKind::Events {
                return Ok(ClassifyOutcome::Skip(BulkSkipReason::UnsupportedForEvents));
            }
            if item.status == ItemStatus::Done {
                return Ok(ClassifyOutcome::Skip(BulkSkipReason::AlreadyDone));
            }
            Ok(ClassifyOutcome::Apply(PlannedAction::Complete))
        }
    }
}

async fn execute_action(
    conn: &mut PgConnection,
    household_id: Uuid,
    actor: &Actor,
    item: &Item,
    action: PlannedAction,
    household_timezone: &str,
    now: DateTime<Utc>,
) -> Result<Option<Uuid>, DomainError> {
    let event_id = match action {
        PlannedAction::MoveList { target_list_id } => {
            items::update_with_event(
                conn,
                household_id,
                actor,
                item.id,
                item.version,
                ItemPatch {
                    list_id: Some(target_list_id),
                    ..ItemPatch::default()
                },
                household_timezone,
                now,
                false,
            )
            .await?
            .1
        }
        PlannedAction::Assign { assignee_user_id } => {
            items::update_with_event(
                conn,
                household_id,
                actor,
                item.id,
                item.version,
                ItemPatch {
                    assignee_user_id: match assignee_user_id {
                        Some(uid) => Field::Value(uid),
                        None => Field::Null,
                    },
                    ..ItemPatch::default()
                },
                household_timezone,
                now,
                true,
            )
            .await?
            .1
        }
        PlannedAction::ClearDue { has_due_at } => {
            let patch = if has_due_at {
                ItemPatch {
                    due_at: Field::Null,
                    ..ItemPatch::default()
                }
            } else {
                ItemPatch {
                    due_date: Field::Null,
                    ..ItemPatch::default()
                }
            };
            items::update_with_event(
                conn,
                household_id,
                actor,
                item.id,
                item.version,
                patch,
                household_timezone,
                now,
                false,
            )
            .await?
            .1
        }
        PlannedAction::RescheduleDue(due) => {
            items::reschedule_occurrence_with_event(
                conn,
                household_id,
                actor,
                item.id,
                item.version,
                due,
                household_timezone,
                now,
            )
            .await?
            .1
        }
        PlannedAction::Delete => {
            items::soft_delete_with_event(conn, household_id, actor, item.id, now)
                .await?
                .1
        }
        PlannedAction::Complete => {
            items::complete_with_event(
                conn,
                household_id,
                actor,
                item.id,
                Some(item.version),
                household_timezone,
                now,
            )
            .await?
            .1
        }
    };
    Ok(event_id)
}

#[cfg(test)]
mod tests {
    use chrono::{NaiveDate, NaiveTime, TimeZone};

    use super::*;
    use crate::domain::models::{ItemPriority, ItemSource, Recurrence, RecurrenceFreq};
    use crate::domain::search::FilterSpec;

    fn sample_list(kind: ListKind) -> List {
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap();
        List {
            id: Uuid::now_v7(),
            household_id: Uuid::now_v7(),
            kind,
            name: "List".into(),
            is_default: false,
            is_archived: false,
            position: 0,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        }
    }

    fn sample_item(list_id: Uuid) -> Item {
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap();
        Item {
            id: Uuid::now_v7(),
            household_id: Uuid::now_v7(),
            list_id,
            title: "Task".into(),
            notes: None,
            status: ItemStatus::Open,
            priority: ItemPriority::Normal,
            due_at: None,
            due_date: None,
            end_at: None,
            end_date: None,
            assignee_user_id: None,
            created_by_user_id: None,
            source: ItemSource::Telegram,
            capture_id: None,
            completed_at: None,
            completed_by_user_id: None,
            quantity: None,
            unit: None,
            category_id: None,
            position: 1,
            version: 1,
            recurrence: None,
            reminder_mode: crate::domain::models::ItemReminderMode::Default,
            reminder_offsets: None,
            remind_at: None,
            created_at: now,
            updated_at: now,
            deleted_at: None,
            tags: Vec::new(),
            subtasks: Vec::new(),
        }
    }

    #[test]
    fn resolve_effective_user_id_checks_consistency() {
        let u1 = Uuid::now_v7();
        let u2 = Uuid::now_v7();

        assert_eq!(
            resolve_effective_user_id(&BulkTarget::ItemIds(vec![Uuid::now_v7()]), Some(u1))
                .expect("item_ids uses viewer_user_id"),
            Some(u1)
        );
        assert_eq!(
            resolve_effective_user_id(
                &BulkTarget::Filter {
                    filter: FilterSpec::default(),
                    user_id: Some(u1),
                },
                None
            )
            .expect("filter uses target user_id"),
            Some(u1)
        );
        assert_eq!(
            resolve_effective_user_id(
                &BulkTarget::View {
                    view_id: Uuid::now_v7(),
                    user_id: Some(u1),
                },
                Some(u1)
            )
            .expect("matching viewer and target user_id"),
            Some(u1)
        );
        let err = resolve_effective_user_id(
            &BulkTarget::Filter {
                filter: FilterSpec::default(),
                user_id: Some(u1),
            },
            Some(u2),
        )
        .expect_err("mismatched viewer and target user_id must fail");
        assert!(matches!(err, DomainError::Validation(_)));
    }

    #[test]
    fn classify_move_list_rules() {
        let tasks = sample_list(ListKind::Tasks);
        let tasks_other = sample_list(ListKind::Tasks);
        let shopping = sample_list(ListKind::Shopping);
        let item = sample_item(tasks.id);
        let actor = Actor::system(ActorType::System);
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap();
        let tz = parse_timezone("Europe/Moscow").unwrap();

        assert_eq!(
            classify_item(
                &item,
                &tasks,
                &BulkOperation::MoveList {
                    list_id: shopping.id
                },
                Some(&shopping),
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::WrongKind)
        );
        assert_eq!(
            classify_item(
                &item,
                &tasks,
                &BulkOperation::MoveList { list_id: tasks.id },
                Some(&tasks),
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::Unchanged)
        );
        assert_eq!(
            classify_item(
                &item,
                &tasks,
                &BulkOperation::MoveList {
                    list_id: tasks_other.id
                },
                Some(&tasks_other),
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Apply(PlannedAction::MoveList {
                target_list_id: tasks_other.id
            })
        );
    }

    #[test]
    fn classify_assign_rules() {
        let tasks = sample_list(ListKind::Tasks);
        let shopping = sample_list(ListKind::Shopping);
        let checklist = sample_list(ListKind::Checklist);
        let u1 = Uuid::now_v7();
        let actor = Actor::system(ActorType::System);
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap();
        let tz = parse_timezone("Europe/Moscow").unwrap();

        let shop_item = sample_item(shopping.id);
        assert_eq!(
            classify_item(
                &shop_item,
                &shopping,
                &BulkOperation::Assign {
                    assignee_user_id: Some(u1)
                },
                None,
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::UnsupportedForKind)
        );

        let check_item = sample_item(checklist.id);
        assert_eq!(
            classify_item(
                &check_item,
                &checklist,
                &BulkOperation::Assign {
                    assignee_user_id: Some(u1)
                },
                None,
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::UnsupportedForKind)
        );

        let mut done_task = sample_item(tasks.id);
        done_task.status = ItemStatus::Done;
        assert_eq!(
            classify_item(
                &done_task,
                &tasks,
                &BulkOperation::Assign {
                    assignee_user_id: Some(u1)
                },
                None,
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::AlreadyDone)
        );

        let mut assigned_task = sample_item(tasks.id);
        assigned_task.assignee_user_id = Some(u1);
        assert_eq!(
            classify_item(
                &assigned_task,
                &tasks,
                &BulkOperation::Assign {
                    assignee_user_id: Some(u1)
                },
                None,
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::Unchanged)
        );
        assert_eq!(
            classify_item(
                &assigned_task,
                &tasks,
                &BulkOperation::Assign {
                    assignee_user_id: None
                },
                None,
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Apply(PlannedAction::Assign {
                assignee_user_id: None
            })
        );
    }

    #[test]
    fn classify_reschedule_presets_clear_and_explicit() {
        let tasks = sample_list(ListKind::Tasks);
        let events = sample_list(ListKind::Events);
        let actor = Actor::system(ActorType::System);
        let tz = parse_timezone("Europe/Moscow").unwrap();
        // 2026-12-20 12:00 MSK = 09:00 UTC.
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap();

        // NextWeek on future date shifts +7 from item's date, not from today.
        let mut future_task = sample_item(tasks.id);
        future_task.due_date = Some(NaiveDate::from_ymd_opt(2026, 12, 30).unwrap());
        assert_eq!(
            classify_item(
                &future_task,
                &tasks,
                &BulkOperation::Reschedule(BulkReschedule::Preset(BulkDuePreset::NextWeek)),
                None,
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Apply(PlannedAction::RescheduleDue(Due::AllDay(
                NaiveDate::from_ymd_opt(2027, 1, 6).unwrap()
            )))
        );

        // NextWeek on overdue timed task shifts +7 from today preserving local time 14:00 MSK.
        let mut overdue_timed = sample_item(tasks.id);
        overdue_timed.due_at = Some(
            resolve_local(
                tz,
                NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
                NaiveTime::from_hms_opt(14, 0, 0).unwrap(),
            )
            .unwrap(),
        );
        let expected_at = resolve_local(
            tz,
            NaiveDate::from_ymd_opt(2026, 12, 27).unwrap(),
            NaiveTime::from_hms_opt(14, 0, 0).unwrap(),
        )
        .unwrap();
        assert_eq!(
            classify_item(
                &overdue_timed,
                &tasks,
                &BulkOperation::Reschedule(BulkReschedule::Preset(BulkDuePreset::NextWeek)),
                None,
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Apply(PlannedAction::RescheduleDue(Due::Timed(expected_at)))
        );

        // Clear on event -> UnsupportedForEvents; on recurring task -> UnsupportedForRecurrence.
        let mut event = sample_item(events.id);
        event.due_at = Some(now);
        assert_eq!(
            classify_item(
                &event,
                &events,
                &BulkOperation::Reschedule(BulkReschedule::Preset(BulkDuePreset::Clear)),
                None,
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::UnsupportedForEvents)
        );
        // Changing event from timed to all-day -> IncompatibleDueKind.
        assert_eq!(
            classify_item(
                &event,
                &events,
                &BulkOperation::Reschedule(BulkReschedule::DueDate(
                    NaiveDate::from_ymd_opt(2026, 12, 25).unwrap()
                )),
                None,
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::IncompatibleDueKind)
        );

        let mut recurring = sample_item(tasks.id);
        recurring.due_date = Some(NaiveDate::from_ymd_opt(2026, 12, 21).unwrap());
        recurring.recurrence = Some(Recurrence {
            freq: RecurrenceFreq::Weekly,
            interval: 1,
            byweekday: vec![1],
            until: None,
            timezone: "Europe/Moscow".into(),
            anchor_date: NaiveDate::from_ymd_opt(2026, 12, 21).unwrap(),
            month_rule: None,
            occurrence_date: None,
            occurrence_time: None,
        });
        assert_eq!(
            classify_item(
                &recurring,
                &tasks,
                &BulkOperation::Reschedule(BulkReschedule::Preset(BulkDuePreset::Clear)),
                None,
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::UnsupportedForRecurrence)
        );

        // Clear on task without due -> Unchanged.
        let no_due = sample_item(tasks.id);
        assert_eq!(
            classify_item(
                &no_due,
                &tasks,
                &BulkOperation::Reschedule(BulkReschedule::Preset(BulkDuePreset::Clear)),
                None,
                &actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::Unchanged)
        );
    }

    #[test]
    fn classify_delete_and_complete_rules() {
        let tasks = sample_list(ListKind::Tasks);
        let events = sample_list(ListKind::Events);
        let owner_id = Uuid::now_v7();
        let member_id = Uuid::now_v7();
        let member_actor = Actor::user(member_id, UserRole::Member);
        let owner_actor = Actor::user(owner_id, UserRole::Owner);
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 9, 0, 0).unwrap();
        let tz = parse_timezone("Europe/Moscow").unwrap();

        let mut owner_item = sample_item(tasks.id);
        owner_item.created_by_user_id = Some(owner_id);
        assert_eq!(
            classify_item(
                &owner_item,
                &tasks,
                &BulkOperation::Delete,
                None,
                &member_actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::Forbidden)
        );
        assert_eq!(
            classify_item(
                &owner_item,
                &tasks,
                &BulkOperation::Delete,
                None,
                &owner_actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Apply(PlannedAction::Delete)
        );

        let event_item = sample_item(events.id);
        assert_eq!(
            classify_item(
                &event_item,
                &events,
                &BulkOperation::Complete,
                None,
                &owner_actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::UnsupportedForEvents)
        );

        let mut done_task = sample_item(tasks.id);
        done_task.status = ItemStatus::Done;
        assert_eq!(
            classify_item(
                &done_task,
                &tasks,
                &BulkOperation::Complete,
                None,
                &owner_actor,
                tz,
                now,
            )
            .unwrap(),
            ClassifyOutcome::Skip(BulkSkipReason::AlreadyDone)
        );
    }
}
