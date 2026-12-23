# Proposal

## Why

Голосовое управление переносится в отдельный оркестратор `services/brain` (репозиторий `home`), который получает локально определённого говорящего (`speaker_id`) от `voice-core` и работает с Tasklerq напрямую по REST API v1, сохраняя `tasklerq-ha` для настенной панели и аварийного резерва. Сейчас в домене и модели `Capture-0.8B` (`capture-v4`) уже готова привязка автора к контексту («я/мне → автор»), а в репозитории поиска уже есть предикат `mine_for`, но внешний HTTP API не принимает автора в `/api/v1/capture` и `/api/v1/captures/undo-last`, не атрибутирует участника в мутациях `/api/v1/items/*`, не отдаёт `assignee_user_id` в `CaptureItem` и `CalendarEvent` и не выставляет фильтр `mine_for` в `/api/v1/search` и `/api/v1/calendar`.

## What Changes

**Внешний capture и отмена (`POST /api/v1/capture`, `/captures/*`)**
- `POST /api/v1/capture` принимает опциональное поле `author_user_id: Option<Uuid>`. При передаче проверяется принадлежность активному участнику текущего household **после** `capture_requests::reserve` (чужой, удалённый или несуществующий UUID возвращает `422`, а `ReservationGuard` освобождает резерв, не ломая replay уже завершённого запроса). В `request_hash` идемпотентности поле включается только при `Some(...)` для обратной совместимости с `tasklerq-ha`.
- `author_user_id` пробрасывается в `draft::load_context_for` (чтобы `capture-v4` и `Capture-0.8B` разрешали «я/мне» на говорящего), `RunFields`, `LlmValidation.actor` при аудите ошибок валидации, `NewCapture`, `auto`/`draft`/`fallback`-ветки и `integration_actor_for` (с сохранением `actor_type = voice | home_assistant` и роли `owner` для API-токена).
- В `CaptureItem` (`CaptureResponse.items[]`) добавляется `assignee_user_id: Option<Uuid>` с `#[serde(default)]` (совместимо с replay сохранённых ответов `capture_requests` и клиентом `tasklerq-ha 0.3.0`); `DraftItem` хранит `assignee_user_id` независимо от валидности остальных полей.
- `POST /api/v1/captures/{id}/confirm`, `POST /api/v1/captures/{id}/undo` и `POST /api/v1/captures/undo-last` наследуют `draft.user_id` в `actor.user_id` через `resolve_draft_actor`, если участник ещё активен (иначе `None`).
- `POST /api/v1/captures/undo-last` получает `DefaultBodyLimit::max(capture::BODY_LIMIT_BYTES)` и принимает опциональное JSON-тело через `OptionalApiJson<UndoLastRequest>` с полем `author_user_id: Option<Uuid>`: пустое тело (с `Content-Type` или без него) отменяет последний голосовой capture household; непустое тело без `application/json` (`415`) или с невалидным JSON (`422`) отклоняется в общем JSON-конверте ошибок, не выполняя чужую отмену молча; при указании `author_user_id` проверяется активный участник (`422` иначе) и отменяется последний голосовой capture именно этого автора за окно 10 минут.

**Атрибуция актора на всех мутациях `/items/*`**
- Единый общий хелпер валидации активного участника и сборки интеграционного актора используется во всех шести мутациях элементов: `POST /api/v1/lists/{id}/items`, `PATCH /api/v1/items/{id}`, `POST /api/v1/items/{id}/complete`, `POST /api/v1/items/{id}/reopen`, `POST /api/v1/items/{id}/undo` и `DELETE /api/v1/items/{id}`.
- Все шесть мутаций принимают опциональные `actor_user_id: Option<Uuid>` и `source: Option<ItemSource>` (для `complete`, `reopen`, `undo`, `delete` — через общий экстрактор `OptionalApiJson`, безопасно обрабатывающий пустое тело с любым `Content-Type` и отклоняющий непустое тело без `application/json` или с битым JSON в JSON-конверте). При `source = ha_voice` актор получает `actor_type = voice`, иначе `home_assistant` (даже если `actor_user_id = None`), не меняя сохранённый `items.source`; роль остаётся `Some(UserRole::Owner)` для интеграционного токена. Это позволяет Telegram-уведомлениям (`notice_sync`), сводке-чеклисту (`0019`) и журналу выполнений показывать `· <Имя>` (для других участников и в журнале) и применять штатные правила `can_undo`.
- Голосовые задачи и события действий с `author_user_id`/`actor_user_id` в Telegram подчиняются тем же правилам удаления и отмены, что действия из Telegram (`owner` или сам участник; другой `member` не удаляет чужую задачу и не отменяет чужое действие).

**Персональные выборки (`/search` и `/calendar`) и документация**
- `GET /api/v1/search` поддерживает опциональный query-параметр `mine_for=<uuid>` (свои и общие задачи в неархивных списках вида `tasks`, по действующему предикату `mine_predicate`); одновременная передача `mine_for` и `assignee_user_id`, как и чужой/удалённый `mine_for`, отклоняется с `422`.
- `CalendarEvent` (`GET /api/v1/calendar` и `GET /api/v1/snapshot`) включает поле `assignee_user_id: Option<Uuid>` (обратно-совместимо с `tasklerq-ha 0.3.0`); `GET /api/v1/calendar` дополнительно поддерживает опциональный query-параметр `mine_for=<uuid>` (свои и общие задачи и события с `assignee_user_id IS NULL OR assignee_user_id = mine_for`; чужой/удалённый UUID → `422`).
- Обновляются `docs/ha-api.md` (новые поля, правила `OptionalApiJson` для пустых/непустых тел в §1.4/§4.5–§4.8/§7.5 и отдельный раздел `GET /api/v1/search`) и `docs/roadmap.md` (фиксация переноса основного голоса в `services/brain` и актуального состояния задела `user_identities`/`user_aliases`).

## Non-goals

- Миграции БД: все необходимые колонки (`capture_drafts.user_id`, `items.created_by_user_id`, `items.completed_by_user_id`, `item_events.actor_user_id`) и индекс `capture_source_applied_idx` уже существуют.
- Таблицы `user_identities` (`ha_person ↔ telegram`) и `user_aliases` («жена», «муж», «мама»): маппинг `speaker_id → user_id` и нормализация алиасов для голоса живут на стороне `services/brain`; переход контракта LLM на `capture-v5` и переобучение `Capture-0.8B` в этот change не входят.
- `Idempotency-Key` на `POST /api/v1/lists/{id}/items` (потребует новой таблицы и миграции — отложено до проектирования адаптера расходников `05-tasklerq-and-home-routines` в `home`).
- Новые HTTP-эндпоинты для пошаговых ответов на `clarifications` и изменение типа поля `clarifications: Vec<String>` (которое жёстко парсит `tasklerq-ha 0.3.0`).
- Веб-интерфейс для участников household, мобильное приложение, CalDAV, групповые чаты, SaaS, HA add-on и изменения в коде `tasklerq-ha`.

## Capabilities

### New Capabilities

<!-- Новых capability не вводится. -->

### Modified Capabilities

- `llm-capture`: опциональное поле `author_user_id` в `POST /api/v1/capture` (валидация после резерва идемпотентности, учёт в `request_hash` при `Some`, проброс в контекст LLM и все ветки применения/fallback), `assignee_user_id` в `CaptureItem`, наследование активного `draft.user_id` (с откатом на `None` при удалении участника) в `confirm`/`undo`/`undo-last` и опциональное JSON-тело с `author_user_id` в `POST /api/v1/captures/undo-last`.
- `task-management`: опциональная атрибуция участника (`actor_user_id`, `source`) и безопасный разбор опционального JSON-тела (`OptionalApiJson`) на всех внешних мутациях `/api/v1/lists/{id}/items` и `/api/v1/items/{id}/*`, согласование правил авторства, удаления и отмены для внешних элементов и действий с `actor_user_id`, параметр `mine_for` в `GET /api/v1/search`, поле `assignee_user_id` и параметр `mine_for` в `GET /api/v1/calendar`.

*(Примечание: для `calendar-events` и `home-assistant-bridge` дельта-спеки не требуются — календарные вхождения описаны в `task-management`, а требования к компоненту `tasklerq-ha` не меняются и остаются обратно-совместимыми.)*

## Impact

- Миграции БД: нет (0 миграций).
- Контракт LLM (`capture-v4`) и модель `Capture-0.8B`: без изменений.
- Код:
  - `src/http/api/mod.rs` (`ensure_active_member`, `integration_actor_for`, `parse_uuid`, `OptionalApiJson`, `DefaultBodyLimit` на `/captures/undo-last`),
  - `src/http/api/dto.rs`, `src/http/api/items.rs`,
  - `src/http/api/capture/mod.rs`, `src/http/api/capture/idempotency.rs`, `src/http/api/captures.rs`,
  - `src/capture/validate.rs` (`DraftItem.assignee_user_id`),
  - `src/storage/repositories/drafts.rs` (`last_voice_applied` с опциональным `author_user_id`),
  - `src/http/api/search.rs`, `src/http/api/calendar.rs`, `src/domain/calendar.rs` (`CalendarEvent.assignee_user_id`).
- Тесты: `tests/integration/capture_api.rs`, `tests/integration/capture_idempotency.rs`, `tests/integration/capture_fallback.rs`, `tests/integration/api.rs`, `tests/integration/calendar.rs`, `tests/integration/ha_api_examples.rs`, `tests/integration/item_lifecycle.rs`, `tests/integration/http_contract.rs` (безбазовые проверки конверта `OptionalApiJson`).
- Документация: `docs/ha-api.md`, `docs/roadmap.md`.
- Обратная совместимость: полная для `tasklerq-ha 0.2.0`/`0.3.0` и для replay сохранённых записей `capture_requests`.
