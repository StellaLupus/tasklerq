# Design

## Context

Change `0024-filters-saved-views` влит в `main` (`26d4230`, PR #45) и оставил готовые стыки под `0025`:
- В [`src/storage/repositories/items/find.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/find.rs) выделены `FilterContext`, `push_candidates_cte` и `push_from_and_where` (уже исключают `i.deleted_at IS NULL`, `l.deleted_at IS NULL` и `NOT l.is_archived`) специально для третьей проекции `matching_ids`.
- В [`src/telegram/bot/views.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/views.rs) у `Screen::BuiltInView` футер оставлен с одной кнопкой `[🎛 Фильтры]` под слот `[☑️ Выбрать]`.
- В [`src/http/api/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/mod.rs) готовы экстракторы `WriteAuth` (`ha:write` до разбора тела), `ApiJson<T>` и `OptionalApiJson<T>`, а `AppState::now()` ([`src/http/router.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/router.rs)) обеспечивает детерминированное время в HTTP-тестах.

Ключевые технические ограничения существующей кодовой базы, выявленные при аудите:
- Одиночные `items::soft_delete` и `items::complete` ([`src/storage/repositories/items/lifecycle.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/lifecycle.rs)) **не проверяют** `l.is_archived`/`l.deleted_at`; `items::update_inner` ([`src/storage/repositories/items/write.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/write.rs)) отвергает одновременные `due_at = Field::Null` и `due_date = Field::Null` (`Field::is_set` истинно и для `Null`); `validate_fields_for_kind` не запрещает `due` на `Shopping`/`Done`; а `DueChange::KeepSeries` с очисткой срока обходит нормализацию повторений.
- `lists::delete` ([`src/storage/repositories/lists.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/lists.rs)), `jobs::domain::apply_event_advance` ([`src/jobs/domain.rs`](file:///home/stellalupus/work_home/tasklerq/src/jobs/domain.rs)) и ветка `deleted_at IS NOT NULL` в `members::detach` ([`src/storage/repositories/members.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/members.rs)) увеличивают `items.version` без записи в `item_events` — поэтому `bulk::undo` обязан сверять `after.version == current.version`, как `items::undo_last`.
- Существующие интеграционные тесты [`tests/integration/notification_batch_actions.rs`](file:///home/stellalupus/work_home/tasklerq/tests/integration/notification_batch_actions.rs) проверяют подстроку `"Пока были тихие часы"` для группового snooze (`!deferred && all_snooze`). Поэтому контекстный заголовок `👤 Назначено` должен срабатывать **строго** при `!any_deferred && all_assignment`.
- В [`src/telegram/bot/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/mod.rs) `Ctx::in_step` откатывает `SAVEPOINT bot_step`, если обработчик возвращает `Fail::User`, а `From<DomainError> for Fail` превращает любой `DomainError::Conflict` в общий `CHANGED_STATE_MESSAGE`.
- В [`src/telegram/bot/shopping.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/shopping.rs) строки покупок уже используют `☐`/`☑` для отметки «куплено», а `conversation_states` хранит 1 строку на чат с `FORM_TTL = 15 минут` (очищается на `Action::Go` при `to != Screen::Form`).

## Goals / Non-Goals

**Goals:**
- Реализовать единый доменный движок массовых операций (`reschedule`, `move_list`, `assign`, `delete`, `complete`) с транзакционным partial apply, защитой от deadlock, лимитом `MAX_BULK_ITEMS = 100` и режимом `dry_run`.
- Ввести аддитивную миграцию `0031_bulk_operations.sql` (откат на образы со схемами `0001..0030` сохраняется) для 10-минутного частичного батчевого undo с проверкой `event_id` и `after.version == current.version` и безопасной обработкой устаревших ссылок.
- Предотвратить спам уведомлений при массовом назначении и его undo через существующий `notification_batches` (`batched = true`) без новой миграции.
- Добавить режим массового выбора `Form::BulkSelect` на экранах видов/поиска `0024` и канонических экранах задач (`List(Tasks)`, `Mine`) и REST API `/api/v1/items/bulk` + `/undo`.

**Non-Goals:**
- Режим `☑️ Выбрать` на `Shopping`/`Checklist`; исправление прав `member` в `shopping::clear_do`.
- Ручной текстовый ввод даты в массовом `reschedule` в Telegram; заголовок `Idempotency-Key` на `/items/bulk`.
- Категории покупок (`0026`), гибкие напоминания (`0027`), импорт JSON, изменения `capture-v4` и `tasklerq-ha`.

## Decisions

### 1. Доменные типы (`src/domain/bulk.rs`) и коды пропуска

Вводится модуль `src/domain/bulk.rs` с константой `pub const MAX_BULK_ITEMS: usize = 100` и типами:
- `BulkTarget`: `ItemIds(Vec<Uuid>)` | `Filter { filter: FilterSpec, user_id: Option<Uuid> }` | `View { view_id: Uuid, user_id: Option<Uuid> }`.
- `BulkOperation`:
  - `MoveList { list_id: Uuid }`
  - `Assign { assignee_user_id: Option<Uuid> }`
  - `Reschedule(BulkReschedule)`
  - `Delete`
  - `Complete`
- `BulkReschedule`: `Preset(BulkDuePreset)` (`Today` | `Tomorrow` | `NextWeek` | `Clear`) | `DueAt(DateTime<Utc>)` | `DueDate(NaiveDate)`.
- `BulkSkipReason` (`#[serde(rename_all = "snake_case")]`):
  - Для применения: `NotFound`, `Forbidden`, `WrongKind`, `UnsupportedForKind`, `UnsupportedForEvents`, `UnsupportedForRecurrence`, `IncompatibleDueKind`, `AlreadyDone`, `Unchanged`.
  - Для отмены: `NotFound`, `AlreadyUndone` (элемент уже был откатан одиночным undo — `latest.undo_of == Some(entry.event_id)`), `ModifiedAfter` (элемент изменён после массовой операции или изменилась его `version`), `ListUnavailable`.
- `BulkEntry { item_id: Uuid, event_id: Uuid }` — хранится в `bulk_operations.entries`.
- `BulkResult { bulk_operation_id: Option<Uuid>, applied_count: usize, applied_ids: Vec<Uuid>, skipped: Vec<BulkSkipped> }`.
- `BulkUndoResult { bulk_operation_id: Uuid, undone_count: usize, undone_ids: Vec<Uuid>, skipped: Vec<BulkSkipped> }`.

### 2. Третья проекция `items::matching_ids` и глобальная валидация целей

В [`src/storage/repositories/items/find.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/find.rs) добавляется:
```rust
pub async fn matching_ids(
    conn: &mut PgConnection,
    household_id: Uuid,
    viewer_timezone: &str,
    household_timezone: &str,
    now: DateTime<Utc>,
    spec: &FilterSpec,
    viewer_user_id: Option<Uuid>,
    limit: usize,
) -> Result<Vec<Uuid>, DomainError>
```
Функция строит `FilterContext::new(...)`, вызывает `push_candidates_cte` и `push_from_and_where` и выполняет `SELECT i.id ... ORDER BY i.id ASC LIMIT (limit + 1)`.
- Если `ids.len() > MAX_BULK_ITEMS` (`100`) — возвращается `DomainError::Validation("too many matching items; narrow the filter to at most 100 items")`.
- Для `BulkTarget::ItemIds(raw)`: проверка `1 <= raw.len() <= MAX_BULK_ITEMS` выполняется **до** дедупликации (непротиворечивый верхний предел `1..=100`, после чего массив дедуплицируется и сортируется).
- Проверка `user_id`: если `user_id: Some(uid)` передан в **любой** из трёх целей (`item_ids`, `filter`, `view_id`), он единообразно валидируется через `ensure_active_member` (`422` для чужого/удалённого/несуществующего) и задаёт личный `viewer_tz` (fallback `household.timezone`).
- Для `BulkTarget::View { view_id, user_id }`: строгий порядок проверок из `0024` (`ensure_active_member` при `user_id.is_some()` → `saved_views::get_visible` с `404` для чужого `personal`-вида **до** проверки требования `user_id` при `assignee = mine` → `422` если `mine` без `user_id`).
- Глобальная предвалидация `operation` до цикла по элементам:
  - `MoveList { list_id }`: `lists::get_visible(conn, household_id, list_id)` — при `NotFound` → `DomainError::Validation("target list is not found or archived")` (`422`).
  - `Assign { assignee_user_id: Some(uid) }`: `users::get(conn, household_id, uid)` — при `NotFound` → `DomainError::Validation("assignee_user_id is not an active household member")` (`422`).

### 3. Транзакционный partial apply, защита от deadlock и матрица правил

Репозиторий `src/storage/repositories/bulk.rs`:
- Перед первой блокировкой `item_ids` дедуплицируются и сортируются по возрастанию (`ids.sort_unstable(); ids.dedup();`), затем обрабатываются строго в этом порядке.
- **Блокировка без deadlock на `lists`:** при `dry_run = false` блокируется **только** строка `items` через `FOR UPDATE OF i` (либо `row_by_id(..., true)` + отдельное чтение `lists` без блокировки, как в [`src/storage/repositories/items/write.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/write.rs)) — `FOR UPDATE` на `lists` не берётся, поэтому параллельные операции над разными списками и `INSERT INTO items` не конфликтуют. При `dry_run = true` чтение идёт без блокировок и без записей в БД.
- Если элемент не найден, удалён (`i.deleted_at IS NOT NULL`) или его список удалён/архивирован (`l.deleted_at IS NOT NULL OR l.is_archived`) → `skipped: NotFound`.
- Матрица поэлементных проверок (единая для `dry_run = true` и `dry_run = false`):
  1. **`MoveList { list_id }`**: `item_list.kind != target.kind` → `WrongKind`; `item.list_id == target.id` → `Unchanged`; иначе `items::update` с `ItemPatch { list_id: Some(target.id), ..ItemPatch::default() }`.
  2. **`Assign { assignee_user_id }`**: `item_list.kind` in `(Shopping, Checklist)` → `UnsupportedForKind`; `item.status == Done` → `AlreadyDone`; `item.assignee_user_id == assignee_user_id` → `Unchanged`; иначе `items::update` с `ItemPatch { assignee_user_id: match target { Some(u) => Field::Value(u), None => Field::Null }, .. }` и `batched_assignment = true`.
  3. **`Reschedule(spec)`**:
     - `item_list.kind` in `(Shopping, Checklist)` → `UnsupportedForKind`;
     - `item.status == Done` → `AlreadyDone`;
     - `BulkDuePreset::Clear`: если `item_list.kind == Events` → `UnsupportedForEvents`; если `item.recurrence.is_some()` → `UnsupportedForRecurrence`; если `item.due_at.is_none() && item.due_date.is_none()` → `Unchanged`; иначе выставляется `Field::Null` **только** для заполненного поля (`due_at` или `due_date`), оставляя второе `Field::Missing` (по образцу [`src/telegram/bot/card.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/card.rs), иначе `items::update_inner` отклонит оба `Field::Null` как взаимоисключающие!).
     - `BulkDuePreset::Today | Tomorrow | NextWeek`: **для всех не-`Clear` переносов (и `Tasks`, и `Events`) используется `DueChange::KeepSeries`** (`items::reschedule_occurrence` / `update_with_options`), чтобы перенос повторяющейся задачи или события сдвигал только текущее вхождение, не меняя `rule.anchor_date`. Целевые локальные даты в `viewer_tz`:
       - `Today` → `today`;
       - `Tomorrow` → `today + 1 день`;
       - `NextWeek` → `current_local_date.map_or(today, |d| d.max(today)) + 7 дней` (идентично `QuickDue::WeekLater` в [`src/telegram/bot/card.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/card.rs), чтобы задачи со сроком в будущем не сдвигались назад).
       Если у элемента есть `due_at`, сохраняется его локальное время суток через `domain::recurrence::resolve_local(viewer_tz, target_date, local_time)`; если `due_at.is_none()` — ставится `due_date = Field::Value(target_date)` (при `due_at = Field::Missing`). Для `Events` `items::update_inner` автоматически сдвигает `end_at`/`end_date` на ту же дельту. При совпадении нового срока с текущим → `Unchanged`.
     - Явные `DueAt(dt)` / `DueDate(d)` (REST API): также применяются с `DueChange::KeepSeries` для `Tasks` и `Events`. Для `Events` при смене вида начала (`due_at` ↔ `due_date`) → `IncompatibleDueKind`; для `Tasks` смена вида разрешена (выставляется только целевое поле `Field::Value(...)`, противоположное — `Field::Missing`, как обрабатывает `write.rs`). При совпадении с текущим сроком → `Unchanged`.
  4. **`Delete`**: `ensure_can_modify(actor, item.created_by_user_id)` → `Forbidden`; иначе `items::soft_delete`.
  5. **`Complete`**: `item_list.kind == Events` → `UnsupportedForEvents`; `item.status == Done` → `AlreadyDone`; иначе `items::complete(..., Some(item.version), ...)` (явная версия исключает спец-ветку `version: None` в `lifecycle.rs:54-59`).
- Для каждого реально применённого элемента собирается пара `BulkEntry { item_id, event_id }`.
- Если `!dry_run && !entries.is_empty()` — в той же транзакции вставляется строка в `bulk_operations` и возвращается `bulk_operation_id = Some(id)`. Если `entries.is_empty()` или `dry_run` — запись в `bulk_operations` не создаётся (`bulk_operation_id = None`).

### 4. Аддитивная миграция `0031_bulk_operations.sql`, батчевый Undo и Retention

```sql
CREATE TABLE bulk_operations (
    id            UUID PRIMARY KEY,
    household_id  UUID NOT NULL REFERENCES households(id) ON DELETE CASCADE,
    actor_user_id UUID REFERENCES users(id) ON DELETE SET NULL,
    actor_type    actor_type NOT NULL,
    operation     TEXT NOT NULL CHECK (
        operation IN ('reschedule', 'move_list', 'assign', 'delete', 'complete')
    ),
    entries       JSONB NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    undone_at     TIMESTAMPTZ
);

CREATE INDEX bulk_operations_household_created_idx
    ON bulk_operations (household_id, created_at DESC);

CREATE INDEX bulk_operations_created_at_idx
    ON bulk_operations (created_at);
```

Алгоритм `bulk::undo(conn, household_id, actor, bulk_id, now)` в одной транзакции:
1. `SELECT ... FROM bulk_operations WHERE id = $1 AND household_id = $2 FOR UPDATE` → `DomainError::NotFound` (`404`).
2. Проверка прав по [`can_undo`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/lifecycle.rs) (`actor.user_id` задан и `!can_undo(row.actor_user_id, uid, role)` → `DomainError::Forbidden` `403`; системный/интеграционный актор с `user_id = None` или `role = Owner` имеет право).
3. Если `row.undone_at.is_some()` → `DomainError::conflict_with("bulk operation has already been undone", json!({ "reason": "already_undone" }))` (`409`, `error.code = "conflict"`, `error.details.reason = "already_undone"`).
4. Если `now - row.created_at > Duration::minutes(UNDO_WINDOW_MINUTES)` → `DomainError::conflict_with("undo window has expired", json!({ "reason": items::UNDO_WINDOW_EXPIRED }))` (`409`, `error.details.reason = "undo_window_expired"`).
5. Десериализация `entries: Vec<BulkEntry>`, сортировка по `item_id ASC` (фиксированный порядок блокировок: сначала `bulk_operations`, затем `items` по `item_id ASC`).
6. Для каждого `entry`:
   - Загрузка текущей строки `items` с `FOR UPDATE` (включая `deleted_at IS NOT NULL`, как в `load_item_any`); при отсутствии → `skipped: NotFound`.
   - Загрузка последнего события `item_events` этого элемента:
     - если `latest.undo_of == Some(entry.event_id)` → `skipped: AlreadyUndone` (элемент уже откатили одиночным undo);
     - если `latest.id != entry.event_id || latest.undo_of.is_some()` → `skipped: ModifiedAfter`.
   - Проверка `after.version == current.version` (как в [`items::undo_last`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/lifecycle.rs)): защищает от скрытых изменений без `item_events` (`lists::delete` и `jobs::domain::apply_event_advance`). Единственное допустимое исключение — сброс исполнителя на уже удалённой строке при `members::detach` (`after.deleted_at.is_some() && current.deleted_at.is_some() && after.assignee_user_id == Some(uid) && current.assignee_user_id.is_none() && current.version == after.version + 1` при удалённом `uid`); при любом другом расхождении версии → `skipped: ModifiedAfter`.
   - Извлечение снимка `before: Item` из `latest.payload["before"]`.
   - Проверка `lists::get_visible(conn, household_id, before.list_id)`: если исходный список удалён или заархивирован → `skipped: ListUnavailable`.
   - Проверка `before.assignee_user_id`: если `Some(uid)` и `users::get(conn, household_id, uid)` вернул `NotFound` (участник удалён через `members::detach`), подменяем `before.assignee_user_id = None`.
   - Восстановление состояния новым внутренним хелпером `lifecycle::restore_from_snapshot` (отдельно от существующей приватной `restore_snapshot` для `reopen`/`revert_completion` в [`lifecycle.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/lifecycle.rs)), передающим `batched_assignment = true`: `notify_assignment` вызывается **только** если `updated.deleted_at.is_none() && updated.status == ItemStatus::Open`.
7. **Условие записи `undone_at`:** `UPDATE bulk_operations SET undone_at = $2 WHERE id = $1` выполняется **только при `undone_count > 0`** (если все элементы пропущены, например из-за временно архивного списка, в пределах 10 минут можно разархивировать список и повторить откат).

**Retention и Export:**
- В [`src/jobs/retention.rs`](file:///home/stellalupus/work_home/tasklerq/src/jobs/retention.rs) добавляется `pub purged_bulk_operations: u64` и `DELETE FROM bulk_operations WHERE created_at < $1` с `drafts_cutoff` (`RETENTION_DRAFTS_DAYS`, минимум сутки).
- В `admin::export` (`src/admin/mod.rs`) `bulk_operations` не включается. При откате на образы со схемами `0001..0030` таблица не мешает работе (`MIGRATOR.set_ignore_missing(true)`).

### 5. Батчинг уведомлений при массовом назначении и его Undo

Без изменений схемы БД (`notification_deliveries.batched` и `deferred` уже существуют):
- В `notifications::AssignmentNotice` ([`src/storage/repositories/notifications.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/notifications.rs)) добавляется `pub batched: bool` (все одиночные вызовы передают `false`; `bulk::apply` для `Assign` и `bulk::undo` передают `true`). Внутри `notify_assignment` вызывается `insert_with_flags(..., notice.batched, now)`.
- В `BatchDelivery` / `notifications::batch_deliveries` и в `BatchCandidate` ([`src/jobs/batch.rs`](file:///home/stellalupus/work_home/tasklerq/src/jobs/batch.rs)) добавляется `deferred: bool`.
- В `src/jobs/batch.rs` и `render_batch` ([`src/telegram/bot/notify/batch.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/notify/batch.rs)) вычисляется `BatchHeading` (передаётся в `batch_ui`, с обновлением существующих unit-тестов `batch_ui`):
  - `BatchHeading::Assigned` — **строго** когда `!any_deferred && all_assignment`:
    - заголовок `"👤 Назначено: {count} {ru::tasks(count)}"` (единообразно с одиночным `notify/mod.rs:149`, в том числе если в пачке есть события);
    - общая кнопка `😴 Отложить все на час` **скрывается** (`actions.snooze_all = false`; остаются `✓ Выполнить все`, если есть открытые задачи, и `🗑 Убрать`).
  - `BatchHeading::QuietHours` — во всех остальных случаях (отложенные тихими часами, групповой snooze, смешанные батчи) → прежний заголовок `"🌙 Пока были тихие часы — {count} ..."` и прежние кнопки, сохраняя 100% совместимость со всеми существующими тестами `notification_batch_actions.rs`, `notification_batches.rs` и `notification_manual_release.rs`.

### 6. REST API v1 (`src/http/api/bulk.rs`, `items.rs`, `mod.rs`)

- Регистрация маршрутов в `api::router` ([`src/http/api/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/mod.rs)):
  - `.route("/items/bulk", post(bulk::apply))`
  - `.route("/items/bulk/{id}/undo", post(bulk::undo))`
- `resolve_item_actor` в [`src/http/api/items.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/items.rs) поднимается до `pub(super)` и использует существующую `integration_actor_for(source, actor_user_id)` ([`src/http/api/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/mod.rs), сохраняя `role: Some(UserRole::Owner)`).
- **`POST /api/v1/items/bulk`:**
  - Экстракторы: `WriteAuth(auth)` (`403` до чтения тела) + `ApiJson<BulkRequest>` (`#[serde(deny_unknown_fields)]`).
  - **Точный JSON-контракт `operation` (`#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]`):**
    ```json
    { "type": "move_list", "list_id": "<uuid>" }
    { "type": "assign", "assignee_user_id": "<uuid|null>" }
    { "type": "reschedule", "preset": "today" }      // "today" | "tomorrow" | "next_week" | "clear"
    { "type": "reschedule", "due_at": "2026-12-25T14:00:00+03:00" }
    { "type": "reschedule", "due_date": "2026-12-25" }
    { "type": "delete" }
    { "type": "complete" }
    ```
    Для `reschedule` в JSON должно быть задано **ровно одно** непустое поле из `preset`, `due_at` или `due_date` (явный `null` трактуется как незаданное поле; 0 или ≥2 заданных полей → `422`); для `assign` пропуск поля `assignee_user_id` или явное `null` трактуется одинаково как снятие исполнителя (`None`).
  - Поля `BulkRequest`: ровно одно из `item_ids: Option<Vec<Uuid>>` | `filter: Option<FilterSpec>` | `view_id: Option<Uuid>` (иначе `422`); опциональные `user_id: Option<Uuid>` (валидируется через `ensure_active_member` для всех 3 целей!), `actor_user_id: Option<Uuid>`, `source: Option<ItemSource>`, `#[serde(default)] dry_run: bool`.
  - Время: `state.now()`.
  - Ответ `200 OK`: `BulkResponse { bulk_operation_id, applied_count, applied_ids, skipped }`.
- **`POST /api/v1/items/bulk/{id}/undo`:**
  - Экстракторы: `WriteAuth(auth)` + `Path(raw_id): Path<String>` (`parse_uuid` → JSON `422`) + `OptionalApiJson<ActorRequest>` (`actor_user_id`, `source`).
  - Время: `state.now()`.
  - Ответ `200 OK`: `BulkUndoResponse { bulk_operation_id, undone_count, undone_ids, skipped }`; ошибки `404` (чужой/несуществующий `bulk_id`), `409` (`error.code = "conflict"`, `error.details.reason = "already_undone" | "undo_window_expired"`).

### 7. Telegram UI (`Form::BulkSelect` и `src/telegram/bot/bulk.rs`)

- **Кнопка входа `[☑️ Выбрать]`:**
  - `Screen::BuiltInView` ([`views.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/views.rs)): при `!filtered.hits.is_empty()` → `[☑️ Выбрать] [🎛 Фильтры]`.
  - `Screen::SavedView` ([`views.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/views.rs)): при `!filtered.hits.is_empty()` → отдельным рядом `[☑️ Выбрать]` выше `[🎛 Изменить] [🗑 Удалить]`.
  - `Screen::Results` ([`screens.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/screens.rs)): при `!filtered.hits.is_empty()` → `[☑️ Выбрать]` в ряду действий рядом с `[🎛 Фильтры]` / `[💾 Сохранить вид]`.
  - `Screen::List` (только `list.kind == ListKind::Tasks`, [`screens.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/screens.rs)): строго при `!open.is_empty()` (не считать секцию «Выполнено сегодня») → `[➕ Добавить] [☑️ Выбрать] [📜 История]`.
  - `Screen::Mine` ([`screens.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/screens.rs)): при `!tasks.is_empty()` → `[☑️ Выбрать]`.
  - `Screen::List` для `Shopping`/`Checklist` не меняется.
- **Состояние в `conversation_states` (`Form::BulkSelect`):**
  - `source: BulkSource` (`BuiltIn(BuiltInPreset)` | `SavedView(Uuid)` | `Filter(Box<FilterSpec>)` | `TaskList(Uuid)` | `Mine`), `page: u32`, `selected: Vec<Uuid>` (`<= MAX_BULK_ITEMS`), `step: BulkStep` (`Selecting` | `PickDue` | `PickList` | `PickAssignee` | `ConfirmDelete`), `back: Screen`.
  - Если `source == BulkSource::SavedView(id)` и вид был удалён/стал недоступен во время выбора — `Form::BulkSelect` закрывается и пользователь возвращается на `Screen::Views { page: 0 }` с баннером «Вид был удалён или больше недоступен». Аналогично, если `source == BulkSource::TaskList(id)` и список задач был удалён или заархивирован во время выбора — `Form::BulkSelect` закрывается и пользователь возвращается на `Screen::Menu` с баннером «Список был удалён или отправлен в архив».
- **Рендер, лимит 100 и UX шагов:**
  - `Selecting`: заголовок `Выбор · Выбрано: K из N`, до 8 полноширинных кнопок `[☐/☑ Название · ...]`. При тапе по неотмеченной строке, если `selected.len() >= MAX_BULK_ITEMS (100)` — баннер «Можно выбрать не более 100 элементов» без добавления 101-го.
  - `[☑️ Страницу]`: если на текущей странице есть неотмеченные элементы — добавляет их в `selected` (если суммарно превысит 100 — баннер «Можно выбрать не более 100 элементов» без частичного обрезания/превышения); если все элементы текущей страницы уже отмечены — снимает выделение со всей текущей страницы.
  - `[☑️ Все (N)]`: вызывает `items::matching_ids(..., MAX_BULK_ITEMS)`: при `> 100` показывает баннер «Найдено больше 100 элементов — уточните фильтр или выберите вручную» без обрезания.
  - Панель действий: при `selected.is_empty()` (`K == 0`) кнопки операций **скрыты** (остаются кнопки выбора и `[✖ Отмена]`); при `K >= 1` показываются `[📅 Срок] [📋 В список]`, `[👤 Назначить] [✓ Выполнено]`, `[🗑 Удалить] [✖ Отмена]`.
  - `PickDue`: `[Сегодня] [Завтра]`, `[+1 неделя] [Без срока]`, `[⬅️ Назад]` (возврат к `BulkStep::Selecting` с сохранением `selected`).
  - `PickList`: видимые списки, чей `ListKind` присутствует среди выбранных элементов и в которых лежит не весь выбранный набор данного `ListKind` (то есть перенос изменит хотя бы 1 элемент), + `[⬅️ Назад]` к `BulkStep::Selecting`. Если таких списков нет — баннер «Нет другого списка того же вида» на шаге `Selecting`.
  - `PickAssignee`: `[👥 Общая]` + кнопки активных участников household + `[⬅️ Назад]` к `BulkStep::Selecting`.
  - `ConfirmDelete`: всегда обязательный шаг; показывает число выбранных и при наличии `recurrence.is_some()` предупреждает об удалении всей серии; кнопки `[🗑 Да, удалить] [⬅️ Назад]` (возврат к `BulkStep::Selecting` с сохранением `selected`).
- **Завершение, `Action::BulkUndo` и защита от отката `SAVEPOINT`:**
  - После `bulk::apply` и `bulk::undo` (когда запись в БД уже выполнена!) обработчик очищает `conversation_states`, проверяет доступность экрана `back` (например, для `Screen::List(id)` — `lists::get_visible`, для `Screen::SavedView(id)` — `saved_views::get_visible`) и при недоступности подменяет экран возврата на `Screen::Menu`, **никогда не возвращая `Fail::User` после записи в БД**, чтобы `Ctx::in_step` не откатил `SAVEPOINT bot_step`.
  - В `Action::BulkUndo` ошибки `bulk::undo` разбираются явно до `Fail`: `Conflict` с `details["reason"] == "undo_window_expired"` → баннер «Время отмены истекло»; `"already_undone"` → «Операция уже отменена»; `NotFound` → «Нечего отменять»; `Forbidden` → «Отменить может только автор операции или владелец». При успехе показывается баннер «Отменено: N» (или «Отменено: N · пропущено: M»).
- **Маршрутизация текста (все точки: `routing.rs`, `forms/{mod,actions,view}.rs`, `bot/mod.rs`):** `Form::BulkSelect` получает `TextRoute::BulkBlocked` (подсказка `None`; в `forms::on_text` разбор не запускается и показывается баннер «Сначала завершите или отмените выбор»; в `bot/mod.rs` при протухшей форме `TextRoute::BulkBlocked` вызывает `forms::expired(ctx)`); `every_screen_hint_matches_the_text_route` расширяется на `Form::BulkSelect`.

## Risks / Trade-offs

- **Параллельные изменения между выбором и применением:** транзакционный partial apply корректно пропускает изменившиеся/удалённые элементы через `skipped[]`.
- **Порядок элементов в `Form::BulkSelect` для `List(Tasks)` и `Mine`:** используется единый `items::list_filtered_page` (`DueAsc`), а не секции `sort_tasks` канонического экрана — сохраняет стабильную пагинацию при выборе всех открытых задач списка.
- **15-минутный TTL `conversation_states`:** любой клик внутри `Form::BulkSelect` продлевает TTL; при истечении срабатывает штатный `forms::expired`.
- **Отправленные одиночные уведомления при массовом `delete`/`reschedule`:** `notice_sync` закрывает отправленные одиночные уведомления только при `complete` и смене `assignee`; для `delete`/`reschedule` отменяются `pending`-доставки (`delivery::cancel_stale`), а живая сводка обновляется через `digest_sync`.
