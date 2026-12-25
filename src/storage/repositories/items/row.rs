//! Строка `items` и сборка `Item` с тегами и подзадачами.

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use sqlx::{FromRow, PgConnection};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::models::{
    Item, ItemPriority, ItemReminderMode, ItemSource, ItemStatus, MonthRule, Recurrence,
    RecurrenceFreq, Subtask,
};
use crate::domain::recurrence::Due;
use crate::storage::repositories::{subtasks, tags};

pub(super) const ITEM_COLUMNS: &str = "i.id, i.household_id, i.list_id, i.title, i.notes, \
    i.status, i.priority, i.due_at, i.due_date, i.end_at, i.end_date, i.assignee_user_id, \
    i.created_by_user_id, i.source, i.capture_id, i.completed_at, \
    i.completed_by_user_id, i.quantity::float8 AS quantity, i.unit, i.category_id, i.position, \
    i.version, i.recurrence_freq, i.recurrence_interval, i.recurrence_byweekday, \
    i.recurrence_until, i.recurrence_timezone, i.recurrence_anchor_date, \
    i.recurrence_month_rule, i.recurrence_occurrence_date, \
    i.recurrence_occurrence_time, i.reminder_mode, i.reminder_offsets, i.remind_at, \
    i.created_at, i.updated_at, i.deleted_at";

#[derive(Debug, Clone, FromRow)]
pub(super) struct ItemRow {
    pub(super) id: Uuid,
    pub(super) household_id: Uuid,
    pub(super) list_id: Uuid,
    pub(super) title: String,
    pub(super) notes: Option<String>,
    pub(super) status: ItemStatus,
    pub(super) priority: ItemPriority,
    pub(super) due_at: Option<DateTime<Utc>>,
    pub(super) due_date: Option<NaiveDate>,
    pub(super) end_at: Option<DateTime<Utc>>,
    pub(super) end_date: Option<NaiveDate>,
    pub(super) assignee_user_id: Option<Uuid>,
    pub(super) created_by_user_id: Option<Uuid>,
    pub(super) source: ItemSource,
    pub(super) capture_id: Option<Uuid>,
    pub(super) completed_at: Option<DateTime<Utc>>,
    pub(super) completed_by_user_id: Option<Uuid>,
    pub(super) quantity: Option<f64>,
    pub(super) unit: Option<String>,
    pub(super) category_id: Option<Uuid>,
    pub(super) position: i32,
    pub(super) version: i32,
    pub(super) recurrence_freq: Option<RecurrenceFreq>,
    pub(super) recurrence_interval: Option<i16>,
    pub(super) recurrence_byweekday: Option<Vec<i16>>,
    pub(super) recurrence_until: Option<NaiveDate>,
    pub(super) recurrence_timezone: Option<String>,
    pub(super) recurrence_anchor_date: Option<NaiveDate>,
    pub(super) recurrence_month_rule: Option<MonthRule>,
    pub(super) recurrence_occurrence_date: Option<NaiveDate>,
    pub(super) recurrence_occurrence_time: Option<NaiveTime>,
    pub(super) reminder_mode: Option<String>,
    pub(super) reminder_offsets: Option<Vec<i32>>,
    pub(super) remind_at: Option<DateTime<Utc>>,
    pub(super) created_at: DateTime<Utc>,
    pub(super) updated_at: DateTime<Utc>,
    pub(super) deleted_at: Option<DateTime<Utc>>,
}

impl ItemRow {
    pub(super) fn recurrence(&self) -> Option<Recurrence> {
        let freq = self.recurrence_freq?;
        let anchor_date = self.recurrence_anchor_date?;
        Some(Recurrence {
            freq,
            interval: self.recurrence_interval.unwrap_or(1),
            byweekday: self.recurrence_byweekday.clone().unwrap_or_default(),
            until: self.recurrence_until,
            timezone: self.recurrence_timezone.clone().unwrap_or_default(),
            anchor_date,
            month_rule: self.recurrence_month_rule,
            occurrence_date: self.recurrence_occurrence_date,
            occurrence_time: self.recurrence_occurrence_time,
        })
    }

    pub(super) fn due(&self) -> Option<Due> {
        match (self.due_at, self.due_date) {
            (Some(at), None) => Some(Due::Timed(at)),
            (None, Some(date)) => Some(Due::AllDay(date)),
            _ => None,
        }
    }
}

pub(super) async fn row_by_id(
    conn: &mut PgConnection,
    household_id: Uuid,
    item_id: Uuid,
    include_deleted: bool,
    for_update: bool,
) -> Result<ItemRow, DomainError> {
    let mut sql =
        format!("SELECT {ITEM_COLUMNS} FROM items i WHERE i.id = $1 AND i.household_id = $2");
    if !include_deleted {
        sql.push_str(" AND i.deleted_at IS NULL");
    }
    if for_update {
        sql.push_str(" FOR UPDATE");
    }

    sqlx::query_as::<_, ItemRow>(&sql)
        .bind(item_id)
        .bind(household_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(DomainError::NotFound)
}

pub(super) async fn load_item(
    conn: &mut PgConnection,
    household_id: Uuid,
    item_id: Uuid,
) -> Result<Item, DomainError> {
    let row = row_by_id(conn, household_id, item_id, false, false).await?;
    hydrate_one(conn, row).await
}

pub(super) async fn load_item_any(
    conn: &mut PgConnection,
    household_id: Uuid,
    item_id: Uuid,
) -> Result<Item, DomainError> {
    let row = row_by_id(conn, household_id, item_id, true, false).await?;
    hydrate_one(conn, row).await
}

/// Загрузить элемент для массовых операций (`bulk::apply` / `bulk::undo`) с
/// опциональным включением удалённых и блокировкой строго строки `items`.
pub(crate) async fn load_for_bulk(
    conn: &mut PgConnection,
    household_id: Uuid,
    item_id: Uuid,
    include_deleted: bool,
    for_update: bool,
) -> Result<Option<Item>, DomainError> {
    match row_by_id(conn, household_id, item_id, include_deleted, for_update).await {
        Ok(row) => Ok(Some(hydrate_one(conn, row).await?)),
        Err(DomainError::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) async fn hydrate_one(
    conn: &mut PgConnection,
    row: ItemRow,
) -> Result<Item, DomainError> {
    let mut items = hydrate_many(conn, vec![row]).await?;
    Ok(items.remove(0))
}

/// Теги и подзадачи всех строк загружаются двумя запросами, а не по два на
/// элемент.
pub(super) async fn hydrate_many(
    conn: &mut PgConnection,
    rows: Vec<ItemRow>,
) -> Result<Vec<Item>, DomainError> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    let mut tags = tags::for_items(conn, &ids).await?;
    let mut subtasks = subtasks::for_items(conn, &ids).await?;

    Ok(rows
        .into_iter()
        .map(|row| {
            let tags = tags.remove(&row.id).unwrap_or_default();
            let subtasks = subtasks.remove(&row.id).unwrap_or_default();
            row_to_item(row, tags, subtasks)
        })
        .collect())
}

pub(super) fn reminder_mode_from_db(raw: Option<&str>) -> ItemReminderMode {
    match raw {
        Some("mute") => ItemReminderMode::Mute,
        Some("custom") => ItemReminderMode::Custom,
        _ => ItemReminderMode::Default,
    }
}

pub(super) fn reminder_mode_to_db(mode: ItemReminderMode) -> Option<&'static str> {
    match mode {
        ItemReminderMode::Default => None,
        ItemReminderMode::Mute => Some("mute"),
        ItemReminderMode::Custom => Some("custom"),
    }
}

pub(super) fn reminder_offsets_from_db(raw: Option<Vec<i32>>) -> Option<Vec<u16>> {
    raw.and_then(|values| {
        let converted: Vec<u16> = values
            .into_iter()
            .filter_map(|v| u16::try_from(v).ok())
            .collect();
        (!converted.is_empty()).then_some(converted)
    })
}

pub(super) fn reminder_offsets_to_db(offsets: Option<&[u16]>) -> Option<Vec<i32>> {
    offsets.map(|values| values.iter().copied().map(i32::from).collect())
}

fn row_to_item(
    row: ItemRow,
    tags: Vec<crate::domain::models::Tag>,
    subtasks: Vec<Subtask>,
) -> Item {
    let recurrence = row.recurrence();
    let reminder_mode = reminder_mode_from_db(row.reminder_mode.as_deref());
    let reminder_offsets = reminder_offsets_from_db(row.reminder_offsets);
    Item {
        id: row.id,
        household_id: row.household_id,
        list_id: row.list_id,
        title: row.title,
        notes: row.notes,
        status: row.status,
        priority: row.priority,
        due_at: row.due_at,
        due_date: row.due_date,
        end_at: row.end_at,
        end_date: row.end_date,
        assignee_user_id: row.assignee_user_id,
        created_by_user_id: row.created_by_user_id,
        source: row.source,
        capture_id: row.capture_id,
        completed_at: row.completed_at,
        completed_by_user_id: row.completed_by_user_id,
        quantity: row.quantity,
        unit: row.unit,
        category_id: row.category_id,
        position: row.position,
        version: row.version,
        recurrence,
        reminder_mode,
        reminder_offsets,
        remind_at: row.remind_at,
        created_at: row.created_at,
        updated_at: row.updated_at,
        deleted_at: row.deleted_at,
        tags,
        subtasks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reminder_mode_from_db_handles_known_null_and_unknown() {
        assert_eq!(reminder_mode_from_db(None), ItemReminderMode::Default);
        assert_eq!(
            reminder_mode_from_db(Some("default")),
            ItemReminderMode::Default
        );
        assert_eq!(reminder_mode_from_db(Some("mute")), ItemReminderMode::Mute);
        assert_eq!(
            reminder_mode_from_db(Some("custom")),
            ItemReminderMode::Custom
        );
        assert_eq!(
            reminder_mode_from_db(Some("future_mode")),
            ItemReminderMode::Default
        );
    }

    #[test]
    fn reminder_offsets_from_db_skips_out_of_range_without_panicking() {
        assert_eq!(reminder_offsets_from_db(None), None);
        assert_eq!(reminder_offsets_from_db(Some(vec![])), None);
        assert_eq!(
            reminder_offsets_from_db(Some(vec![1440, 15])),
            Some(vec![1440, 15])
        );
        assert_eq!(
            reminder_offsets_from_db(Some(vec![-5, 60, 100_000])),
            Some(vec![60])
        );
    }
}
