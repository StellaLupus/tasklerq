//! DTO REST API.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::bulk::{
    BulkDuePreset, BulkOperation, BulkReschedule, BulkResult, BulkSkipped, BulkUndoResult,
};
use crate::domain::calendar::CalendarEvent;
use crate::domain::models::{
    Field, Household, Item, ItemPatch, ItemPriority, ItemSource, List, ListKind, RecurrenceInput,
    SubtaskInput, User,
};
use crate::domain::search::{FilterSpec, SavedView, SavedViewScope};
use crate::domain::shopping::{ShoppingCategory, ShoppingStore};

use super::super::error::ApiError;

/// Прогресс подзадач.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Progress {
    /// Выполнено.
    pub done: usize,
    /// Всего.
    pub total: usize,
}

/// Элемент в ответе API.
#[derive(Debug, Clone, Serialize)]
pub struct ItemResponse {
    /// Поля элемента.
    #[serde(flatten)]
    pub item: Item,
    /// Прогресс подзадач.
    pub subtask_progress: Progress,
}

impl From<Item> for ItemResponse {
    fn from(item: Item) -> Self {
        let (done, total) = item.subtask_progress();
        Self {
            item,
            subtask_progress: Progress { done, total },
        }
    }
}

/// Household и участники.
#[derive(Debug, Serialize)]
pub struct HouseholdResponse {
    /// Household.
    pub household: Household,
    /// Участники.
    pub members: Vec<User>,
}

/// Создание списка.
#[derive(Debug, Deserialize)]
pub struct CreateListRequest {
    /// Тип списка.
    pub kind: ListKind,
    /// Название.
    pub name: String,
}

/// Изменение списка.
#[derive(Debug, Deserialize)]
pub struct UpdateListRequest {
    /// Новое название.
    pub name: Option<String>,
    /// Архивировать или вернуть из архива.
    pub is_archived: Option<bool>,
}

/// Создание элемента.
#[derive(Debug, Deserialize)]
pub struct CreateItemRequest {
    /// Название.
    pub title: String,
    /// Описание.
    pub notes: Option<String>,
    /// Приоритет.
    pub priority: Option<ItemPriority>,
    /// Срок со временем; у события — начало.
    pub due_at: Option<DateTime<Utc>>,
    /// Вседневный срок; у события — начало.
    pub due_date: Option<NaiveDate>,
    /// Конец события со временем.
    pub end_at: Option<DateTime<Utc>>,
    /// Последний день вседневного события включительно.
    pub end_date: Option<NaiveDate>,
    /// Исполнитель.
    pub assignee_user_id: Option<Uuid>,
    /// Количество.
    pub quantity: Option<f64>,
    /// Единица измерения.
    pub unit: Option<String>,
    /// Теги.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Подзадачи.
    #[serde(default)]
    pub subtasks: Vec<SubtaskInput>,
    /// Повторение.
    pub recurrence: Option<RecurrenceInput>,
    /// Источник; по умолчанию `api`.
    pub source: Option<ItemSource>,
    /// Участник, от имени которого создаётся элемент.
    #[serde(default)]
    pub actor_user_id: Option<Uuid>,
    /// Категория (отдел) покупки; только для `ListKind::Shopping`.
    #[serde(default)]
    pub category_id: Field<Uuid>,
}

/// Изменение элемента с обязательной версией.
#[derive(Debug, Deserialize)]
pub struct UpdateItemRequest {
    /// Ожидаемая версия.
    pub version: i32,
    /// Участник, от имени которого выполняется изменение.
    #[serde(default)]
    pub actor_user_id: Option<Uuid>,
    /// Источник действия (влияет только на `actor_type`, не меняет `items.source`).
    #[serde(default)]
    pub source: Option<ItemSource>,
    /// Остальные поля.
    #[serde(flatten)]
    pub patch: ItemPatch,
}

/// Необязательная версия и атрибуция для complete/reopen.
#[derive(Debug, Default, Deserialize)]
pub struct VersionRequest {
    /// Ожидаемая версия.
    #[serde(default)]
    pub version: Option<i32>,
    /// Участник, от имени которого выполняется действие.
    #[serde(default)]
    pub actor_user_id: Option<Uuid>,
    /// Источник действия (влияет только на `actor_type`, не меняет `items.source`).
    #[serde(default)]
    pub source: Option<ItemSource>,
}

/// Необязательная атрибуция для undo/delete.
#[derive(Debug, Default, Deserialize)]
pub struct ActorRequest {
    /// Участник, от имени которого выполняется действие.
    #[serde(default)]
    pub actor_user_id: Option<Uuid>,
    /// Источник действия (влияет только на `actor_type`, не меняет `items.source`).
    #[serde(default)]
    pub source: Option<ItemSource>,
}

/// Ответ со списком элементов.
#[derive(Debug, Serialize)]
pub struct ItemsResponse {
    /// Элементы.
    pub items: Vec<ItemResponse>,
}

/// Результат поиска.
#[derive(Debug, Serialize)]
pub struct SearchItemResponse {
    /// Поля элемента.
    #[serde(flatten)]
    pub item: ItemResponse,
    /// Название списка.
    pub list_name: String,
    /// Тип списка.
    pub list_kind: ListKind,
    /// Релевантность.
    pub rank: f64,
}

/// Страница поиска.
#[derive(Debug, Serialize)]
pub struct SearchResponse {
    /// Найденные элементы.
    pub items: Vec<SearchItemResponse>,
    /// Курсор следующей страницы.
    pub next_cursor: Option<String>,
}

/// Список сохранённых видов.
#[derive(Debug, Serialize)]
pub struct SavedViewsResponse {
    /// Доступные сохранённые виды.
    pub views: Vec<SavedView>,
}

/// Создание сохранённого вида.
#[derive(Debug, Deserialize)]
pub struct CreateSavedViewRequest {
    /// Название вида.
    pub name: String,
    /// Область видимости (`household` или `personal`).
    pub scope: SavedViewScope,
    /// Владелец для `personal`-вида (`None` для `household`).
    #[serde(default)]
    pub owner_user_id: Option<Uuid>,
    /// Спецификация фильтра.
    pub filter: FilterSpec,
}

/// Изменение сохранённого вида (`scope` и `owner_user_id` неизменяемы).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateSavedViewRequest {
    /// Новое название.
    #[serde(default)]
    pub name: Option<String>,
    /// Новая спецификация фильтра.
    #[serde(default)]
    pub filter: Option<FilterSpec>,
}

/// Календарные вхождения.
#[derive(Debug, Serialize)]
pub struct CalendarResponse {
    /// События.
    pub events: Vec<CalendarEvent>,
}

/// Инкрементальный снапшот для Home Assistant.
#[derive(Debug, Serialize)]
pub struct SnapshotResponse {
    /// Время сервера.
    pub server_time: DateTime<Utc>,
    /// Курсор следующего запроса.
    pub next_since: DateTime<Utc>,
    /// Списки.
    pub lists: Vec<List>,
    /// Изменённые элементы.
    pub items: Vec<ItemResponse>,
    /// Идентификаторы удалённых элементов.
    pub deleted_item_ids: Vec<Uuid>,
    /// Календарные события.
    pub calendar_events: Vec<CalendarEvent>,
    /// Календарь усечён до лимита вхождений (полный горизонт отдаёт
    /// `GET /calendar`).
    pub calendar_truncated: bool,
}

/// Действие массовой операции в REST API v1.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BulkOperationDto {
    /// Перенос в другой список того же вида.
    MoveList {
        /// Целевой список.
        list_id: Uuid,
    },
    /// Назначение или снятие исполнителя (`null` или отсутствие поля — снять).
    Assign {
        /// Новый исполнитель.
        #[serde(default)]
        assignee_user_id: Option<Uuid>,
    },
    /// Перенос или очистка срока (ровно одно из `preset`, `due_at`, `due_date`).
    Reschedule {
        /// Относительный пресет или очистка.
        #[serde(default)]
        preset: Option<BulkDuePreset>,
        /// Явные дата и время.
        #[serde(default)]
        due_at: Option<DateTime<Utc>>,
        /// Явная календарная дата без времени.
        #[serde(default)]
        due_date: Option<NaiveDate>,
    },
    /// Мягкое удаление.
    Delete {},
    /// Завершение.
    Complete {},
}

impl BulkOperationDto {
    /// Провалидировать и преобразовать DTO в доменную операцию.
    pub fn into_domain(self) -> Result<BulkOperation, ApiError> {
        match self {
            Self::MoveList { list_id } => Ok(BulkOperation::MoveList { list_id }),
            Self::Assign { assignee_user_id } => Ok(BulkOperation::Assign { assignee_user_id }),
            Self::Reschedule {
                preset,
                due_at,
                due_date,
            } => match (preset, due_at, due_date) {
                (Some(preset), None, None) => {
                    Ok(BulkOperation::Reschedule(BulkReschedule::Preset(preset)))
                }
                (None, Some(due_at), None) => {
                    Ok(BulkOperation::Reschedule(BulkReschedule::DueAt(due_at)))
                }
                (None, None, Some(due_date)) => {
                    Ok(BulkOperation::Reschedule(BulkReschedule::DueDate(due_date)))
                }
                _ => Err(ApiError::validation(
                    "reschedule requires exactly one of preset, due_at, or due_date",
                )),
            },
            Self::Delete {} => Ok(BulkOperation::Delete),
            Self::Complete {} => Ok(BulkOperation::Complete),
        }
    }
}

/// Запрос массовой операции `POST /api/v1/items/bulk`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BulkRequest {
    /// Явный список идентификаторов элементов (1–100).
    #[serde(default)]
    pub item_ids: Option<Vec<Uuid>>,
    /// Спецификация фильтра.
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    /// Идентификатор сохранённого вида.
    #[serde(default)]
    pub view_id: Option<Uuid>,
    /// Необязательный участник (личный часовой пояс, `mine`, личный вид).
    #[serde(default)]
    pub user_id: Option<Uuid>,
    /// Участник, от имени которого выполняется действие.
    #[serde(default)]
    pub actor_user_id: Option<Uuid>,
    /// Источник действия (влияет на `actor_type`).
    #[serde(default)]
    pub source: Option<ItemSource>,
    /// Выполняемая операция.
    pub operation: BulkOperationDto,
    /// Режим предпросмотра без записи в БД.
    #[serde(default)]
    pub dry_run: bool,
}

/// Ответ на `POST /api/v1/items/bulk`.
#[derive(Debug, Serialize)]
pub struct BulkResponse {
    /// Идентификатор записи в `bulk_operations` (`null` при `dry_run` или `applied_count == 0`).
    pub bulk_operation_id: Option<Uuid>,
    /// Число применённых (или расчётных при `dry_run`) элементов.
    pub applied_count: usize,
    /// Идентификаторы применённых элементов.
    pub applied_ids: Vec<Uuid>,
    /// Пропущенные элементы с причинами.
    pub skipped: Vec<BulkSkipped>,
}

impl From<BulkResult> for BulkResponse {
    fn from(result: BulkResult) -> Self {
        Self {
            bulk_operation_id: result.bulk_operation_id,
            applied_count: result.applied_count,
            applied_ids: result.applied_ids,
            skipped: result.skipped,
        }
    }
}

/// Ответ на `POST /api/v1/items/bulk/{id}/undo`.
#[derive(Debug, Serialize)]
pub struct BulkUndoResponse {
    /// Идентификатор отменённой массовой операции.
    pub bulk_operation_id: Uuid,
    /// Число откаченных элементов.
    pub undone_count: usize,
    /// Идентификаторы откаченных элементов.
    pub undone_ids: Vec<Uuid>,
    /// Пропущенные элементы с причинами.
    pub skipped: Vec<BulkSkipped>,
}

impl From<BulkUndoResult> for BulkUndoResponse {
    fn from(result: BulkUndoResult) -> Self {
        Self {
            bulk_operation_id: result.bulk_operation_id,
            undone_count: result.undone_count,
            undone_ids: result.undone_ids,
            skipped: result.skipped,
        }
    }
}

/// Категория (отдел) покупок в ответе API.
#[derive(Debug, Clone, Serialize)]
pub struct ShoppingCategoryResponse {
    /// Идентификатор.
    pub id: Uuid,
    /// Название отдела.
    pub name: String,
    /// Порядковый номер отдела.
    pub position: i32,
    /// Время создания.
    pub created_at: DateTime<Utc>,
    /// Время изменения.
    pub updated_at: DateTime<Utc>,
}

impl From<ShoppingCategory> for ShoppingCategoryResponse {
    fn from(category: ShoppingCategory) -> Self {
        Self {
            id: category.id,
            name: category.name,
            position: category.position,
            created_at: category.created_at,
            updated_at: category.updated_at,
        }
    }
}

/// Список категорий (отделов) покупок.
#[derive(Debug, Serialize)]
pub struct ShoppingCategoriesResponse {
    /// Отделы в порядке `position`.
    pub categories: Vec<ShoppingCategoryResponse>,
}

/// Создание категории (отдела) покупок.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateShoppingCategoryRequest {
    /// Название отдела.
    pub name: String,
}

/// Переименование категории (отдела) покупок.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateShoppingCategoryRequest {
    /// Новое название отдела.
    pub name: String,
}

/// Перестановка порядка категорий (отделов) покупок.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReorderShoppingCategoriesRequest {
    /// Полный упорядоченный список идентификаторов отделов household.
    pub category_ids: Vec<Uuid>,
}

/// Профиль магазина в ответе API.
#[derive(Debug, Clone, Serialize)]
pub struct ShoppingStoreResponse {
    /// Идентификатор.
    pub id: Uuid,
    /// Название магазина.
    pub name: String,
    /// Настроенные отделы в порядке обхода магазина.
    pub category_ids: Vec<Uuid>,
    /// Время создания.
    pub created_at: DateTime<Utc>,
    /// Время изменения.
    pub updated_at: DateTime<Utc>,
}

impl From<ShoppingStore> for ShoppingStoreResponse {
    fn from(store: ShoppingStore) -> Self {
        Self {
            id: store.id,
            name: store.name,
            category_ids: store.category_ids,
            created_at: store.created_at,
            updated_at: store.updated_at,
        }
    }
}

/// Список магазинов покупок.
#[derive(Debug, Serialize)]
pub struct ShoppingStoresResponse {
    /// Магазины household.
    pub stores: Vec<ShoppingStoreResponse>,
}

/// Создание магазина покупок.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateShoppingStoreRequest {
    /// Название магазина.
    pub name: String,
}

/// Переименование магазина покупок.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateShoppingStoreRequest {
    /// Новое название магазина.
    pub name: String,
}

/// Задание индивидуального порядка отделов магазина.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetStoreOrderRequest {
    /// Упорядоченный список идентификаторов отделов (пустой массив сбрасывает порядок).
    pub category_ids: Vec<Uuid>,
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use chrono::TimeZone;
    use serde_json::{Value, json};

    use super::*;
    use crate::domain::bulk::{
        BulkDuePreset, BulkOperation, BulkReschedule, BulkSkipReason, BulkSkipped,
    };

    #[test]
    fn bulk_operation_dto_parses_all_five_operations() {
        let list_id = Uuid::now_v7();
        let user_id = Uuid::now_v7();

        let move_op: BulkOperationDto = serde_json::from_value(json!({
            "type": "move_list",
            "list_id": list_id,
        }))
        .expect("move_list");
        assert_eq!(
            move_op.into_domain().expect("move_list domain"),
            BulkOperation::MoveList { list_id }
        );

        let assign_user: BulkOperationDto = serde_json::from_value(json!({
            "type": "assign",
            "assignee_user_id": user_id,
        }))
        .expect("assign user");
        assert_eq!(
            assign_user.into_domain().expect("assign user domain"),
            BulkOperation::Assign {
                assignee_user_id: Some(user_id),
            }
        );

        let assign_missing: BulkOperationDto =
            serde_json::from_value(json!({ "type": "assign" })).expect("assign missing");
        assert_eq!(
            assign_missing.into_domain().expect("assign missing domain"),
            BulkOperation::Assign {
                assignee_user_id: None,
            }
        );

        let assign_null: BulkOperationDto = serde_json::from_value(json!({
            "type": "assign",
            "assignee_user_id": null,
        }))
        .expect("assign null");
        assert_eq!(
            assign_null.into_domain().expect("assign null domain"),
            BulkOperation::Assign {
                assignee_user_id: None,
            }
        );

        let reschedule_preset: BulkOperationDto = serde_json::from_value(json!({
            "type": "reschedule",
            "preset": "tomorrow",
        }))
        .expect("reschedule preset");
        assert_eq!(
            reschedule_preset
                .into_domain()
                .expect("reschedule preset domain"),
            BulkOperation::Reschedule(BulkReschedule::Preset(BulkDuePreset::Tomorrow))
        );

        let due_at = Utc.with_ymd_and_hms(2026, 12, 25, 11, 0, 0).unwrap();
        let reschedule_due_at: BulkOperationDto = serde_json::from_value(json!({
            "type": "reschedule",
            "due_at": "2026-12-25T14:00:00+03:00",
        }))
        .expect("reschedule due_at");
        assert_eq!(
            reschedule_due_at
                .into_domain()
                .expect("reschedule due_at domain"),
            BulkOperation::Reschedule(BulkReschedule::DueAt(due_at))
        );

        let due_date = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        let reschedule_due_date: BulkOperationDto = serde_json::from_value(json!({
            "type": "reschedule",
            "due_date": "2026-12-25",
        }))
        .expect("reschedule due_date");
        assert_eq!(
            reschedule_due_date
                .into_domain()
                .expect("reschedule due_date domain"),
            BulkOperation::Reschedule(BulkReschedule::DueDate(due_date))
        );

        let delete_op: BulkOperationDto =
            serde_json::from_value(json!({ "type": "delete" })).expect("delete");
        assert_eq!(
            delete_op.into_domain().expect("delete domain"),
            BulkOperation::Delete
        );

        let complete_op: BulkOperationDto =
            serde_json::from_value(json!({ "type": "complete" })).expect("complete");
        assert_eq!(
            complete_op.into_domain().expect("complete domain"),
            BulkOperation::Complete
        );
    }

    #[test]
    fn bulk_reschedule_rejects_zero_null_or_multiple_fields() {
        let invalid_cases = [
            json!({ "type": "reschedule" }),
            json!({ "type": "reschedule", "preset": null, "due_at": null, "due_date": null }),
            json!({ "type": "reschedule", "preset": "today", "due_date": "2026-12-25" }),
            json!({ "type": "reschedule", "preset": "today", "due_at": "2026-12-25T14:00:00Z" }),
            json!({
                "type": "reschedule",
                "due_at": "2026-12-25T14:00:00Z",
                "due_date": "2026-12-25"
            }),
            json!({
                "type": "reschedule",
                "preset": "clear",
                "due_at": "2026-12-25T14:00:00Z",
                "due_date": "2026-12-25"
            }),
        ];

        for case in invalid_cases {
            let dto: BulkOperationDto =
                serde_json::from_value(case.clone()).expect("json syntax valid");
            let err = dto
                .into_domain()
                .expect_err(&format!("expected 422 for {case}"));
            assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
        }
    }

    #[test]
    fn bulk_request_and_operation_reject_unknown_fields() {
        let req_unknown = json!({
            "item_ids": [Uuid::now_v7()],
            "operation": { "type": "delete" },
            "unexpected": true
        });
        assert!(serde_json::from_value::<BulkRequest>(req_unknown).is_err());

        for op_unknown in [
            json!({ "type": "delete", "extra": 1 }),
            json!({ "type": "complete", "extra": 1 }),
            json!({ "type": "assign", "extra": 1 }),
            json!({ "type": "move_list", "list_id": Uuid::now_v7(), "extra": 1 }),
            json!({ "type": "reschedule", "preset": "today", "extra": 1 }),
        ] {
            assert!(
                serde_json::from_value::<BulkOperationDto>(op_unknown.clone()).is_err(),
                "expected unknown field error for {op_unknown}"
            );
        }

        let valid_req = json!({
            "item_ids": [Uuid::now_v7()],
            "operation": { "type": "complete" }
        });
        let parsed: BulkRequest = serde_json::from_value(valid_req).expect("valid BulkRequest");
        assert!(!parsed.dry_run);
        assert!(parsed.item_ids.is_some());
        assert!(parsed.filter.is_none());
        assert!(parsed.view_id.is_none());
    }

    #[test]
    fn bulk_response_serializes_null_operation_id_explicitly() {
        let item_id = Uuid::now_v7();
        let response = BulkResponse::from(BulkResult {
            bulk_operation_id: None,
            applied_count: 1,
            applied_ids: vec![item_id],
            skipped: vec![BulkSkipped {
                item_id: Uuid::now_v7(),
                reason: BulkSkipReason::Unchanged,
            }],
        });

        let value: Value = serde_json::to_value(&response).expect("serialize BulkResponse");
        let obj = value.as_object().expect("json object");
        assert!(
            obj.contains_key("bulk_operation_id"),
            "bulk_operation_id key must be present even when None"
        );
        assert_eq!(obj["bulk_operation_id"], Value::Null);
        assert_eq!(obj["applied_count"], 1);
    }
}
