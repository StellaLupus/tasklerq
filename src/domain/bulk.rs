//! Доменная модель массовых операций над элементами.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::error::DomainError;
use super::search::FilterSpec;

/// Максимальное число элементов в одной массовой операции.
pub const MAX_BULK_ITEMS: usize = 100;

/// Цель массовой операции: явный список, фильтр или сохранённый вид.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkTarget {
    /// Явный список идентификаторов элементов (от 1 до `MAX_BULK_ITEMS`).
    ItemIds(Vec<Uuid>),
    /// Выбор по спецификации фильтра.
    Filter {
        /// Фильтр.
        filter: FilterSpec,
        /// Необязательный участник (для `mine` и личного часового пояса).
        user_id: Option<Uuid>,
    },
    /// Выбор по сохранённому виду.
    View {
        /// Идентификатор сохранённого вида.
        view_id: Uuid,
        /// Необязательный участник (для личного вида, `mine` и часового пояса).
        user_id: Option<Uuid>,
    },
}

/// Действие массовой операции.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkOperation {
    /// Перенос в другой список того же вида.
    MoveList {
        /// Целевой список.
        list_id: Uuid,
    },
    /// Назначение или снятие исполнителя.
    Assign {
        /// Новый исполнитель (`None` — сделать общей).
        assignee_user_id: Option<Uuid>,
    },
    /// Перенос или очистка срока.
    Reschedule(BulkReschedule),
    /// Мягкое удаление.
    Delete,
    /// Завершение.
    Complete,
}

impl BulkOperation {
    /// Имя операции в БД (`bulk_operations.operation`).
    pub fn as_db_str(&self) -> &'static str {
        match self {
            Self::MoveList { .. } => "move_list",
            Self::Assign { .. } => "assign",
            Self::Reschedule(_) => "reschedule",
            Self::Delete => "delete",
            Self::Complete => "complete",
        }
    }
}

/// Вариант изменения срока в массовом `reschedule`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkReschedule {
    /// Относительный пресет или очистка.
    Preset(BulkDuePreset),
    /// Явные дата и время.
    DueAt(DateTime<Utc>),
    /// Явная календарная дата без времени.
    DueDate(NaiveDate),
}

/// Относительный пресет переноса срока в массовой операции.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkDuePreset {
    /// Сегодня.
    Today,
    /// Завтра.
    Tomorrow,
    /// Через неделю (`+7 дней`).
    NextWeek,
    /// Убрать срок.
    Clear,
}

/// Причина пропуска элемента при применении или отмене массовой операции.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkSkipReason {
    /// Элемент не найден, удалён или его список недоступен.
    NotFound,
    /// Недостаточно прав на изменение элемента.
    Forbidden,
    /// Целевой список имеет другой `ListKind`.
    WrongKind,
    /// Операция не поддерживается для вида списка (`Shopping`/`Checklist`).
    UnsupportedForKind,
    /// Операция не поддерживается для событий (`Events`).
    UnsupportedForEvents,
    /// Операция не поддерживается для повторяющихся элементов.
    UnsupportedForRecurrence,
    /// Несовместимый тип срока (`due_at` ↔ `due_date`) для события.
    IncompatibleDueKind,
    /// Элемент уже выполнен.
    AlreadyDone,
    /// Элемент уже находится в целевом состоянии.
    Unchanged,
    /// Элемент уже откатан одиночным undo.
    AlreadyUndone,
    /// Элемент изменён после массовой операции.
    ModifiedAfter,
    /// Исходный список удалён или заархивирован.
    ListUnavailable,
}

/// Пропущенный элемент с машиночитаемой причиной.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkSkipped {
    /// Идентификатор элемента.
    pub item_id: Uuid,
    /// Причина пропуска.
    pub reason: BulkSkipReason,
}

/// Пара `(item_id, event_id)`, сохраняемая в `bulk_operations.entries`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkEntry {
    /// Идентификатор элемента.
    pub item_id: Uuid,
    /// Идентификатор созданного события в `item_events`.
    pub event_id: Uuid,
}

/// Итог применения массовой операции.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkResult {
    /// Идентификатор записи в `bulk_operations` (`None` при `dry_run` или `applied_count == 0`).
    pub bulk_operation_id: Option<Uuid>,
    /// Число изменённых (или подлежащих изменению при `dry_run`) элементов.
    pub applied_count: usize,
    /// Идентификаторы применённых элементов.
    pub applied_ids: Vec<Uuid>,
    /// Пропущенные элементы с причинами.
    pub skipped: Vec<BulkSkipped>,
}

/// Итог отмены массовой операции.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkUndoResult {
    /// Идентификатор отменённой массовой операции.
    pub bulk_operation_id: Uuid,
    /// Число откаченных элементов.
    pub undone_count: usize,
    /// Идентификаторы откаченных элементов.
    pub undone_ids: Vec<Uuid>,
    /// Пропущенные элементы с причинами.
    pub skipped: Vec<BulkSkipped>,
}

/// Проверить `1 <= raw.len() <= MAX_BULK_ITEMS` (до дедупликации),
/// затем отсортировать по возрастанию UUID и удалить дубликаты.
pub fn normalize_item_ids(raw: &[Uuid]) -> Result<Vec<Uuid>, DomainError> {
    if raw.is_empty() {
        return Err(DomainError::Validation(
            "item_ids must contain at least 1 item".into(),
        ));
    }
    if raw.len() > MAX_BULK_ITEMS {
        return Err(DomainError::Validation(format!(
            "item_ids must contain at most {MAX_BULK_ITEMS} items"
        )));
    }
    let mut ids = raw.to_vec();
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_item_ids_rejects_empty() {
        let err = normalize_item_ids(&[]).expect_err("empty list must fail");
        assert!(matches!(err, DomainError::Validation(_)));
    }

    #[test]
    fn normalize_item_ids_accepts_exactly_max_items() {
        let ids: Vec<Uuid> = (0..MAX_BULK_ITEMS)
            .map(|i| Uuid::from_u128(i as u128 + 1))
            .collect();
        let normalized = normalize_item_ids(&ids).expect("100 items must succeed");
        assert_eq!(normalized.len(), MAX_BULK_ITEMS);
        assert_eq!(normalized, ids);
    }

    #[test]
    fn normalize_item_ids_rejects_over_max_even_with_duplicates() {
        let same = Uuid::from_u128(42);
        let raw = vec![same; MAX_BULK_ITEMS + 1];
        let err = normalize_item_ids(&raw).expect_err("101 items with duplicates must fail");
        assert!(matches!(err, DomainError::Validation(_)));
    }

    #[test]
    fn normalize_item_ids_sorts_ascending_and_deduplicates() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let c = Uuid::from_u128(3);
        let normalized = normalize_item_ids(&[c, a, b, a, c]).expect("valid ids");
        assert_eq!(normalized, vec![a, b, c]);
    }

    #[test]
    fn bulk_skip_reason_serde_roundtrip_all_variants() {
        let cases = [
            (BulkSkipReason::NotFound, "\"not_found\""),
            (BulkSkipReason::Forbidden, "\"forbidden\""),
            (BulkSkipReason::WrongKind, "\"wrong_kind\""),
            (
                BulkSkipReason::UnsupportedForKind,
                "\"unsupported_for_kind\"",
            ),
            (
                BulkSkipReason::UnsupportedForEvents,
                "\"unsupported_for_events\"",
            ),
            (
                BulkSkipReason::UnsupportedForRecurrence,
                "\"unsupported_for_recurrence\"",
            ),
            (
                BulkSkipReason::IncompatibleDueKind,
                "\"incompatible_due_kind\"",
            ),
            (BulkSkipReason::AlreadyDone, "\"already_done\""),
            (BulkSkipReason::Unchanged, "\"unchanged\""),
            (BulkSkipReason::AlreadyUndone, "\"already_undone\""),
            (BulkSkipReason::ModifiedAfter, "\"modified_after\""),
            (BulkSkipReason::ListUnavailable, "\"list_unavailable\""),
        ];

        for (variant, expected_json) in cases {
            let serialized = serde_json::to_string(&variant).expect("serialize");
            assert_eq!(serialized, expected_json);
            let deserialized: BulkSkipReason =
                serde_json::from_str(&serialized).expect("deserialize");
            assert_eq!(deserialized, variant);
        }
    }

    #[test]
    fn bulk_due_preset_serde_roundtrip_all_variants() {
        let cases = [
            (BulkDuePreset::Today, "\"today\""),
            (BulkDuePreset::Tomorrow, "\"tomorrow\""),
            (BulkDuePreset::NextWeek, "\"next_week\""),
            (BulkDuePreset::Clear, "\"clear\""),
        ];

        for (variant, expected_json) in cases {
            let serialized = serde_json::to_string(&variant).expect("serialize");
            assert_eq!(serialized, expected_json);
            let deserialized: BulkDuePreset =
                serde_json::from_str(&serialized).expect("deserialize");
            assert_eq!(deserialized, variant);
        }
    }

    #[test]
    fn bulk_entry_result_and_undo_result_serde_roundtrip() {
        let item_id = Uuid::from_u128(10);
        let event_id = Uuid::from_u128(20);
        let op_id = Uuid::from_u128(30);

        let entry = BulkEntry { item_id, event_id };
        let entry_json = serde_json::to_string(&entry).expect("serialize entry");
        assert_eq!(
            serde_json::from_str::<BulkEntry>(&entry_json).expect("deserialize entry"),
            entry
        );

        let result = BulkResult {
            bulk_operation_id: Some(op_id),
            applied_count: 1,
            applied_ids: vec![item_id],
            skipped: vec![BulkSkipped {
                item_id: Uuid::from_u128(11),
                reason: BulkSkipReason::Forbidden,
            }],
        };
        let result_json = serde_json::to_string(&result).expect("serialize result");
        assert_eq!(
            serde_json::from_str::<BulkResult>(&result_json).expect("deserialize result"),
            result
        );

        let undo = BulkUndoResult {
            bulk_operation_id: op_id,
            undone_count: 1,
            undone_ids: vec![item_id],
            skipped: vec![BulkSkipped {
                item_id: Uuid::from_u128(12),
                reason: BulkSkipReason::ModifiedAfter,
            }],
        };
        let undo_json = serde_json::to_string(&undo).expect("serialize undo");
        assert_eq!(
            serde_json::from_str::<BulkUndoResult>(&undo_json).expect("deserialize undo"),
            undo
        );
    }

    #[test]
    fn bulk_operation_as_db_str_matches_schema_check() {
        assert_eq!(
            BulkOperation::MoveList {
                list_id: Uuid::nil()
            }
            .as_db_str(),
            "move_list"
        );
        assert_eq!(
            BulkOperation::Assign {
                assignee_user_id: None
            }
            .as_db_str(),
            "assign"
        );
        assert_eq!(
            BulkOperation::Reschedule(BulkReschedule::Preset(BulkDuePreset::Today)).as_db_str(),
            "reschedule"
        );
        assert_eq!(BulkOperation::Delete.as_db_str(), "delete");
        assert_eq!(BulkOperation::Complete.as_db_str(), "complete");
    }
}
