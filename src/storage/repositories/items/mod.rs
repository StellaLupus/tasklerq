//! Репозиторий элементов, жизненный цикл, журнал и поиск.

pub mod completions;
mod find;
mod lifecycle;
mod read;
mod row;
mod stats;
mod write;

pub use find::{
    FilteredPage, SearchHit, ensure_digest_compatible_view, is_digest_compatible_filter,
    is_digest_compatible_view, list_filtered_page, list_for_digest_view, matching_ids, search,
};
pub use lifecycle::{can_undo, complete, reopen, revert_completion, soft_delete, undo_last};
pub(crate) use lifecycle::{
    complete_with_event, ensure_can_modify, restore_from_snapshot, soft_delete_with_event,
};
pub use read::{
    all_for_export, calendar_items, get, is_deleted, list_by_list, list_by_list_sorted, snapshot,
};
pub(crate) use row::load_for_bulk;
pub use stats::{
    MenuCounts, list_open_mine_tasks, menu_counts, menu_counts_with_timezone, open_counts_by_list,
    open_event_counts_by_list, open_mine_tasks, overdue_tasks,
};
pub use write::{create, reschedule_occurrence, update};
pub(crate) use write::{reschedule_occurrence_with_event, update_with_event};

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde_json::json;

use crate::domain::error::DomainError;
use crate::domain::models::{Item, MonthRule, Recurrence, RecurrenceFreq};
use crate::domain::recurrence::parse_timezone;

/// Предикат «назначена участнику или без исполнителя» (общая задача).
///
/// `param` — номер или имя позиционного параметра с идентификатором
/// участника. Фрагмент только про исполнителя: условие на вид списка
/// добавляет вызывающий запрос (поиск «моих задач», счётчик, сводка 0019).
pub(crate) fn mine_predicate(param: &str) -> String {
    format!("(i.assignee_user_id = {param} OR i.assignee_user_id IS NULL)")
}

/// Окно отмены последнего действия.
pub const UNDO_WINDOW_MINUTES: i64 = 10;

/// Машиночитаемая причина конфликта: окно отмены истекло.
pub const UNDO_WINDOW_EXPIRED: &str = "undo_window_expired";

type RecurrenceColumns = (
    Option<RecurrenceFreq>,
    Option<i16>,
    Option<Vec<i16>>,
    Option<NaiveDate>,
    Option<String>,
    Option<NaiveDate>,
    Option<MonthRule>,
    Option<NaiveDate>,
    Option<NaiveTime>,
);

fn recurrence_values(recurrence: Option<&Recurrence>) -> RecurrenceColumns {
    match recurrence {
        Some(rule) => (
            Some(rule.freq),
            Some(rule.interval),
            (!rule.byweekday.is_empty()).then(|| rule.byweekday.clone()),
            rule.until,
            Some(rule.timezone.clone()),
            Some(rule.anchor_date),
            rule.month_rule,
            rule.occurrence_date,
            rule.occurrence_time,
        ),
        None => (None, None, None, None, None, None, None, None, None),
    }
}

fn version_conflict(current: &Item) -> DomainError {
    DomainError::conflict_with(
        "Task was modified",
        json!({"current_version": current.version, "item": current}),
    )
}

fn local_today(timezone: &str, now: DateTime<Utc>) -> Result<NaiveDate, DomainError> {
    let timezone = parse_timezone(timezone)?;
    Ok(now.with_timezone(&timezone).date_naive())
}
