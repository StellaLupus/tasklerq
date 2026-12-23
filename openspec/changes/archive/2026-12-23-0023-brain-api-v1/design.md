# Design

## Context

Мотивация и границы описаны в `proposal.md`. В домене Tasklerq и контракте
`capture-v4` уже готовы ключевые механизмы для атрибуции участника и персональных
выборок:
- `CaptureContext::with_author` (`src/capture/context.rs:98-102`) и
  `draft::load_context_for` (`src/capture/draft.rs:328-338`) подставляют автора в
  промпт `capture-v4` и в правило `SELF_NAMES` («я/мне/меня → автор»);
- в БД уже существуют колонки `capture_drafts.user_id`,
  `items.created_by_user_id`, `items.completed_by_user_id`,
  `item_events.actor_user_id` (`migrations/0001_init.sql`) и нечастичный индекс
  `capture_source_applied_idx ON capture_drafts (household_id, source,
  applied_at DESC)` (`migrations/0002_indexes.sql:64-65`);
- `notifications::notify_assignment` (`src/storage/repositories/notifications.rs:482`)
  подавляет самоназначение, а `notice_sync`, сводка-чеклист (`0019`,
  `notify::member_name` выводит `· <Имя>` для других участников и скрывает
  самовыполнение) и журнал выполнений уже читают `actor_user_id`/`completed_by_user_id`;
- `items::search` уже реализует предикат `mine_for` (`mine_predicate` в
  `src/storage/repositories/items/find.rs:65-86`).

Изменения локализованы в HTTP-слое (`src/http/api/`), DTO календаря
(`src/domain/calendar.rs`), структуре `DraftItem` (`src/capture/validate.rs`) и
запросе `drafts::last_voice_applied` (`src/storage/repositories/drafts.rs`).
Миграции БД и правки `capture-v4` не требуются.

## Goals / Non-Goals

**Goals:**
- Дать `services/brain` полный, идемпотентный и обратно-совместимый REST-контракт
  v1 для голосового добавления, отмены, чтения личных задач/календаря и
  атрибутированных мутаций элементов.
- Исключить тихую потерю JSON-тела (`author_user_id`, `actor_user_id`, `version`)
  при отсутствии `Content-Type: application/json` и гарантировать единый
  JSON-конверт ошибок API для всех эндпоинтов с опциональным телом.
- Сохранить 100% обратную совместимость с `tasklerq-ha 0.2.0`/`0.3.0`,
  действующим `capture-v4` (`Capture-0.8B`) и replay сохранённых записей
  `capture_requests`.
- Не размывать права безопасности: интеграционный `Actor` сохраняет системный
  `actor_type` (`Voice` или `HomeAssistant`), не проходя проверки
  `require_owner`/`require_user` в `src/auth/access.rs:13-33`.

**Non-Goals:**
- Новые таблицы БД (`user_identities`, `user_aliases`, идемпотентность
  `/lists/{id}/items`) и миграции.
- Смена схемы `capture-v4` на `capture-v5` или изменение типа
  `CaptureResponse.clarifications: Vec<String>`.
- HTTP API ответов на `clarifications` черновика.

## Decisions

### 1. Общие хелперы валидации участника, UUID и интеграционного актора

**Решение:** в `src/http/api/mod.rs` размещаются:
- `ensure_active_member(conn: &mut PgConnection, household_id: Uuid, user_id: Uuid, field: &str) -> Result<Uuid, ApiError>`:
  вызывает `users::get(conn, household_id, user_id)` (проверяет
  `id = $1 AND household_id = $2 AND deleted_at IS NULL`); при
  `DomainError::NotFound` возвращает `ApiError::validation(format!("{field} is not an active household member"))` (`422`), не раскрывая существование
  пользователя в другом household.
- `integration_actor_for(source: ItemSource, user_id: Option<Uuid>) -> Actor`:
  строит `Actor { user_id, role: Some(UserRole::Owner), actor_type }` где
  `actor_type = ActorType::Voice` при `ItemSource::HaVoice` и
  `ActorType::HomeAssistant` для всех остальных вариантов `ItemSource`
  (`integration_actor(source)` делегирует в `integration_actor_for(source, None)`).
- `parse_uuid(value: Option<&str>, field: &str) -> Result<Option<Uuid>, ApiError>`:
  выносится из `src/http/api/search.rs:109` в `src/http/api/mod.rs` для
  переиспользования в `search.rs` и `calendar.rs`.

**Почему так:**
- `src/auth/access.rs` (`require_owner`, `require_user`) проверяет
  `actor.actor_type == ActorType::User`, поэтому `user_id: Some(...)` в
  интеграционном акторе не открывает управление household.
- Сохранение `role: Some(UserRole::Owner)` гарантирует, что доверенный API-токен
  (`ha:write`/`capture:write`) не получит `403` в доменных проверках
  `ensure_can_modify` / `ensure_can_undo` при действии через `brain` от имени
  `Member`, а атрибуция в БД и событиях запишется корректно.
- **Альтернатива:** подставлять реальную `user.role` участника. Отклонено: при
  `POST /captures/{id}/undo` или `DELETE /items/{id}` от имени `Member` через
  доверенный API-токен `brain` возникал бы `403` на чужие/общие позиции.

### 2. Экстрактор `OptionalApiJson<T>` для эндпоинтов с опциональным телом

**Решение:** в `src/http/api/mod.rs` вводится общий экстрактор
`pub struct OptionalApiJson<T>(pub Option<T>)` (реализация `FromRequest<S>` на
базе `axum::body::Bytes` с `Rejection = ApiError`):
1. Читает тело через `Bytes::from_request`: при `StatusCode::PAYLOAD_TOO_LARGE`
   возвращает `ApiError::payload_too_large` (`413`), при прочих `BytesRejection`
   — `ApiError::validation("Invalid request body")` в общем JSON-конверте.
2. Если все байты пустые или пробельные (`bytes.iter().all(u8::is_ascii_whitespace)`)
   → возвращает `Ok(OptionalApiJson(None))` независимо от `Content-Type`
   (клиенты с сессионным `Content-Type: application/json` и пустым телом
   больше не падают с `400` на EOF).
3. Если тело непустое:
   - проверяет essence заголовка `Content-Type` (часть до `;` без учёта регистра
     и пробелов, без добавления новой зависимости `mime` в `Cargo.toml`) на
     `application/json` или `application/*+json`; при отсутствии или другом типе
     возвращает `ApiError::unsupported_media_type` (`415`) в JSON-конверте —
     **непустое тело никогда не игнорируется молча**;
   - разбирает `serde_json::from_slice::<T>(&bytes)`; при синтаксической ошибке,
     невалидном UUID или неизвестном поле (`deny_unknown_fields`) возвращает
     `ApiError::validation("Invalid request body")` (`422`) в JSON-конверте.

**Где применяется:**
- `POST /api/v1/captures/undo-last` (плюс слой
  `DefaultBodyLimit::max(capture::BODY_LIMIT_BYTES)` в `src/http/api/mod.rs:56`,
  как на `POST /api/v1/capture`);
- `POST /api/v1/items/{id}/complete`, `POST /api/v1/items/{id}/reopen`,
  `POST /api/v1/items/{id}/undo` и `DELETE /api/v1/items/{id}`.

**Почему так (вместо сырого `Option<axum::Json<T>>`):**
- В `axum 0.8.9` `OptionalFromRequest` для `Json<T>` проверяет только заголовок
  `Content-Type`: непустой запрос `{"author_user_id": "<A>"}` без заголовка
  молча даёт `Ok(None)`, что на `undo-last` привело бы к отмене чужого capture!
- Кроме того, сырой `Option<Json<T>>` возвращает plain-text `JsonRejection` без
  конверта `{"error": ...}` и `400` на пустом теле с `Content-Type: application/json`.
- `OptionalApiJson` полностью обратно-совместим с `tasklerq-ha` и существующими
  тестами (`tests/integration/api.rs`).

### 3. `author_user_id` в `POST /api/v1/capture`, `request_hash` и порядок проверок

**Решение:**
- В `CaptureRequest` (`src/http/api/capture/mod.rs:170-189`) добавляется
  `#[serde(default)] pub author_user_id: Option<Uuid>`.
- В `request_hash` (`src/http/api/capture/idempotency.rs:73-88`) поле
  `"author_user_id"` вставляется в `serde_json::Map` **только при
  `request.author_user_id.is_some()`**. При `None` канонический JSON и SHA-256
  хеш побайтно совпадают с `v0.3.1`, не ломая replay `tasklerq-ha` через деплой;
  разные `author_user_id` (или `None` vs `Some`) при том же `Idempotency-Key`
  дают разные хеши и отклоняются `422`.
- Валидация `author_user_id` через `ensure_active_member` выполняется **после**
  `capture_requests::reserve` (рядом с проверкой `list_id` в `capture_inner`,
  `src/http/api/capture/mod.rs:411-424`). При `Err(422)` синхронный
  `ReservationGuard::release()` в `capture()` (`src/http/api/capture/mod.rs:268-270`)
  автоматически освобождает резерв ключа, а завершённый replay продолжает
  отдавать сохранённый ответ даже после удаления участника.
- Валидированный `author_user_id` пробрасывается во все 5 точек `capture_inner`:
  1. `draft::load_context_for(&mut conn, auth.household_id, author_user_id, now)`;
  2. `RunFields { user_id: author_user_id, .. }`;
  3. `LlmValidation { actor: integration_actor_for(draft::item_source(source), author_user_id), .. }`
     в `state.audit.llm_validation_failed(...)` (`src/http/api/capture/mod.rs:518-533`);
  4. ветка `Auto` — `integration_actor_for(item_source, author_user_id)` и
     `NewCapture { user_id: author_user_id, .. }`, а также ветка `Draft` —
     `NewCapture { user_id: author_user_id, .. }`;
  5. структура `Fallback` (`user_id: Option<Uuid>`) и `apply_fallback` —
     `integration_actor_for(source, author_user_id)` и
     `NewCapture { user_id: author_user_id, .. }`.

### 4. `assignee_user_id` в `CaptureItem`, `DraftItem` и `CalendarEvent`

**Решение:**
- В `CaptureItem` (`src/http/api/capture/mod.rs:204-224`, `Serialize, Deserialize`)
  добавляется `#[serde(default)] pub assignee_user_id: Option<Uuid>`. Атрибут
  `#[serde(default)]` обязателен для replay ранее сохранённых JSON из
  `capture_requests.response`.
- В `DraftItem` (`src/capture/validate.rs:57-79`, только `#[derive(Debug, Clone)]`,
  без `serde`) добавляется обычное поле `pub assignee_user_id: Option<Uuid>`,
  заполняемое на этапе валидации исполнителя независимо от `item: Option<NewItem>`
  (если другое поле элемента невалидно, `draft_item_response` всё равно отдаёт
  распознанного исполнителя).
- В `CalendarEvent` (`src/domain/calendar.rs:34-53`) добавляется
  `pub assignee_user_id: Option<Uuid>`, заполняемое из `item.item.assignee_user_id`
  в `calendar::expand_item`. Поле автоматически попадает в `GET /api/v1/calendar`
  и `GET /api/v1/snapshot`; проверено, что `tasklerq-ha 0.3.0` игнорирует
  неизвестные ключи.

### 5. Наследование `draft.user_id` в `confirm`/`undo`/`undo-last` и фильтр в `undo-last`

**Решение:**
- В `src/http/api/captures.rs` добавляется вспомогательная функция
  `resolve_draft_actor(conn, household_id, draft)`: если `draft.user_id` задан и
  `users::get(conn, household_id, uid)` возвращает `Ok(_)`, возвращает
  `integration_actor_for(draft::item_source(draft.source), Some(uid))`, иначе
  `integration_actor_for(draft::item_source(draft.source), None)` (если участника
  успели удалить между созданием и `confirm`/`undo`/`undo-last`, операция не
  ломается).
- `resolve_draft_actor` используется единообразно во всех трёх обработчиках:
  `captures::confirm`, `captures::undo` и `captures::undo_last` (чтобы
  `item_events.actor_user_id` при отмене через `undo-last` совпадал с
  `captures/{id}/undo`).
- `POST /api/v1/captures/undo-last` принимает `OptionalApiJson(body): OptionalApiJson<UndoLastRequest>`:
  ```rust
  #[derive(Debug, Default, Deserialize)]
  #[serde(deny_unknown_fields)]
  pub struct UndoLastRequest {
      #[serde(default)]
      pub author_user_id: Option<Uuid>,
  }
  ```
  - При `author_user_id: Some(uid)` выполняется `ensure_active_member`, и
    `drafts::last_voice_applied(conn, household_id, since, author_user_id)`
    (`src/storage/repositories/drafts.rs:401-418`) фильтрует
    `AND ($3::uuid IS NULL OR user_id = $3)` поверх существующего нечастичного
    индекса `capture_source_applied_idx (household_id, source, applied_at DESC)`
    (`migrations/0002_indexes.sql:64-65`). На семейном масштабе за 10-минутное
    окно обратный скан по `(household_id, 'ha_voice', applied_at >= $2)` с
    дофильтрацией `status` и `user_id` достаточен без новой миграции.
  - При `None` (пустое тело или `{"author_user_id": null}`) поведение не меняется.

### 6. Единая атрибуция на всех мутациях `/items/*`

**Решение:** в `src/http/api/dto.rs` и `src/http/api/items.rs`:
- `CreateItemRequest`: добавить `#[serde(default)] pub actor_user_id: Option<Uuid>`
  (`source: Option<ItemSource>` уже есть).
- `UpdateItemRequest`: добавить `#[serde(default)] pub actor_user_id: Option<Uuid>`
  и `#[serde(default)] pub source: Option<ItemSource>` (совместимо с
  `#[serde(flatten)] pub patch: ItemPatch`, у `ItemPatch` нет `deny_unknown_fields`).
- `VersionRequest` (используется в `complete` и `reopen` через `OptionalApiJson`):
  добавить `#[serde(default)] pub actor_user_id: Option<Uuid>` и
  `#[serde(default)] pub source: Option<ItemSource>`.
- Новый `ActorRequest` (для `undo` и `delete` через `OptionalApiJson<ActorRequest>`):
  `#[serde(default)] pub actor_user_id: Option<Uuid>` и
  `#[serde(default)] pub source: Option<ItemSource>`.
- Общая функция `resolve_item_actor(conn, household_id, source, actor_user_id)`
  внутри транзакции проверяет `actor_user_id` через `ensure_active_member` (если
  `Some`) и возвращает `integration_actor_for(source.unwrap_or(ItemSource::Api), user_id)`.
  Для `update`, `complete`, `reopen`, `undo`, `delete` вызов `resolve_item_actor`
  идёт перед обращением к элементу (`422` при невалидном `actor_user_id` до
  `404`/`409`), а `source` влияет **только** на `actor.actor_type` (`Voice` при
  `HaVoice`, `HomeAssistant` для всех остальных вариантов `ItemSource`) и не
  изменяет `items.source`.

### 7. `mine_for` в `GET /api/v1/search` и `GET /api/v1/calendar`

**Решение:**
- `SearchQuery` (`src/http/api/search.rs`): добавить `pub mine_for: Option<String>`.
  - Парсинг через общий `parse_uuid(..., "mine_for")`.
  - Если переданы одновременно `mine_for` и `assignee_user_id` → `422`
    (`"mine_for and assignee_user_id cannot be combined"`).
  - Если `mine_for` задан → проверить `ensure_active_member` (`422` для чужого
    или удалённого UUID) и передать в `SearchFilters.mine_for`.
- `CalendarQuery` (`src/http/api/calendar.rs`): добавить `pub mine_for: Option<String>`.
  - Парсинг через общий `parse_uuid` и проверка через `ensure_active_member`
    (`422` иначе).
  - Фильтрация `items` до `calendar::expand_item`: оставляем элементы, у которых
    `item.item.assignee_user_id.is_none() || item.item.assignee_user_id == Some(mine_for)`.
    В персональный календарь попадают личные и общие задачи и события участника
    (согласовано с `mine_predicate` в утренней сводке `0019`), а лимит
    `MAX_CALENDAR_OCCURRENCES` считается по отфильтрованной выборке.

## Risks / Trade-offs

- **[Права удаления и `can_undo` в Telegram для атрибутированных голосовых действий]** →
  Когда `brain` передаёт `author_user_id`/`actor_user_id`, в
  `items.created_by_user_id` и `item_events.actor_user_id` записывается
  участник (не `NULL`). По действующим `ensure_can_modify` и `can_undo`
  (`src/storage/repositories/items/lifecycle.rs:543-584`) другой участник с
  ролью `member` в Telegram и в утренней сводке не сможет удалить чужую
  голосовую задачу или отменить чужое голосовое выполнение/удаление (только
  сам участник или `owner`, а голосом через API-токен `brain` — всегда за счёт
  `role: Owner`). Это выравнивание с задачами из Telegram явно отражено в
  дельта-спеке `task-management`.
- **[Replay сохранённых `capture_requests` от `v0.3.1`]** → `CaptureItem.assignee_user_id`
  помечен `#[serde(default)]`, а `request_hash` не включает `author_user_id` при
  `None`. Покрывается интеграционным тестом replay со старым форматом JSON.
- **[`DELETE` с телом через прокси]** → Для клиентов без тела (`tasklerq-ha`)
  `DELETE /api/v1/items/{id}` работает без изменений; `services/brain` ходит в
  Tasklerq по локальной сети напрямую.

## Migration Plan

Миграции БД отсутствуют (`0` SQL-файлов). Развёртывание штатное: обновление
образа Tasklerq без даунтайма и без обязательного обновления `tasklerq-ha`.
Откат тегом на `v0.3.1` полностью безопасен: сохранённые `user_id` в
`capture_drafts`, `items` и `item_events` штатно читаются прежним образом.
