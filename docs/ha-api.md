# REST API Tasklerq для Home Assistant

Точный контракт REST API, по которому пишется клиент Home Assistant
(`tasklerq-ha`). Документ описывает только то, что реализовано в коде сервера.

- **Версия API:** `v1` (префикс пути `/api/v1`).
- **Базовый путь:** `/api/v1`; health-эндпоинты (`/health/live`,
  `/health/ready`) находятся вне него и клиенту не нужны.
- Сверено с кодом на коммите 5769ad2.
- **Источник правды:** `src/http/router.rs`, `src/http/api/*.rs`,
  `src/http/error.rs`, `src/http/middleware.rs`, `src/auth/*.rs` и тесты
  `tests/api.rs`, `tests/http_contract.rs`, `tests/capture_api.rs`,
  `tests/calendar.rs`.
- **Язык:** сообщения об ошибках API — английские (для разработчиков);
  `speech` в capture-ответах — русский, для озвучивания.

Карта эндпоинтов, которые нужны компоненту:

| Метод | Путь | Scope | Назначение |
| --- | --- | --- | --- |
| `GET` | `/api/v1/household` | `ha:read` | Household, участники, timezone. |
| `GET` | `/api/v1/members/{id}/notifications` | `ha:read` | Нормализованные настройки уведомлений участника. |
| `PATCH` | `/api/v1/members/{id}/notifications` | `ha:write` | Частично обновить настройки уведомлений участника. |
| `GET` | `/api/v1/lists` | `ha:read` | Все неудалённые списки. |
| `POST` | `/api/v1/lists` | `ha:write` | Создать список. |
| `PATCH` | `/api/v1/lists/{id}` | `ha:write` | Переименовать/архивировать. |
| `DELETE` | `/api/v1/lists/{id}` | `ha:write` | Мягко удалить список и его позиции. |
| `GET` | `/api/v1/lists/{id}/items` | `ha:read` | Позиции списка (для `shopping` поддерживает `?sort=default\|category\|store&store_id=`). |
| `POST` | `/api/v1/lists/{id}/items` | `ha:write` | Создать позицию. |
| `GET` | `/api/v1/items/{id}` | `ha:read` | Карточка позиции. |
| `PATCH` | `/api/v1/items/{id}` | `ha:write` | Изменить позицию (нужна `version`). |
| `DELETE` | `/api/v1/items/{id}` | `ha:write` | Мягко удалить позицию. |
| `POST` | `/api/v1/items/{id}/complete` | `ha:write` | Завершить. |
| `POST` | `/api/v1/items/{id}/reopen` | `ha:write` | Открыть завершённую. |
| `POST` | `/api/v1/items/{id}/undo` | `ha:write` | Отменить последнее действие над позицией. |
| `POST` | `/api/v1/items/bulk` | `ha:write` | Массовая операция над 1–100 позициями (или `dry_run`). |
| `POST` | `/api/v1/items/bulk/{id}/undo` | `ha:write` | Частичный откат массовой операции (окно 10 минут). |
| `GET` | `/api/v1/snapshot` | `ha:read` | Инкрементальный снапшот для координатора. |
| `GET` | `/api/v1/calendar` | `ha:read` | Вхождения за интервал (включая `mine_for`). |
| `GET` | `/api/v1/search` | `ha:read` | Поиск и расширенная фильтрация позиций (включая `mine_for`, `due`, `sort`). |
| `GET` | `/api/v1/views` | `ha:read` | Список сохранённых видов (`household` и при `?user_id=` — `personal`). |
| `POST` | `/api/v1/views` | `ha:write` | Создать сохранённый вид (`household` или `personal`). |
| `GET` | `/api/v1/views/{id}` | `ha:read` | Получить сохранённый вид. |
| `PATCH` | `/api/v1/views/{id}` | `ha:write` | Переименовать и/или обновить `filter` сохранённого вида. |
| `DELETE` | `/api/v1/views/{id}` | `ha:write` | Удалить сохранённый вид. |
| `GET` | `/api/v1/views/{id}/items` | `ha:read` | Выполнить сохранённый вид (курсорная пагинация). |
| `GET` | `/api/v1/shopping/categories` | `ha:read` | Список категорий (отделов) покупок household. |
| `POST` | `/api/v1/shopping/categories` | `ha:write` | Создать категорию покупок (лимит 50). |
| `PATCH` | `/api/v1/shopping/categories/{id}` | `ha:write` | Переименовать категорию покупок. |
| `DELETE` | `/api/v1/shopping/categories/{id}` | `ha:write` | Удалить категорию покупок (сброс `items.category_id` и обновление `updated_at`). |
| `PUT` | `/api/v1/shopping/categories/order` | `ha:write` | Задать полный порядок категорий покупок household. |
| `GET` | `/api/v1/shopping/stores` | `ha:read` | Список магазинов покупок household с порядками отделов. |
| `POST` | `/api/v1/shopping/stores` | `ha:write` | Создать магазин покупок (лимит 20). |
| `PATCH` | `/api/v1/shopping/stores/{id}` | `ha:write` | Переименовать магазин покупок. |
| `DELETE` | `/api/v1/shopping/stores/{id}` | `ha:write` | Удалить магазин покупок. |
| `PUT` | `/api/v1/shopping/stores/{id}/order` | `ha:write` | Задать (или сбросить `[]`) порядок отделов магазина. |
| `POST` | `/api/v1/capture` | `capture:write` | Внешний capture текста. |
| `POST` | `/api/v1/captures/{id}/confirm` | `capture:write` | Подтвердить черновик. |
| `POST` | `/api/v1/captures/{id}/cancel` | `capture:write` | Отменить черновик. |
| `POST` | `/api/v1/captures/{id}/undo` | `capture:write` | Отменить применённый capture. |
| `POST` | `/api/v1/captures/undo-last` | `capture:write` | Отменить последний голосовой capture. |

## 1. Общие соглашения

### 1.1 Аутентификация и scopes

Все эндпоинты требуют заголовок:

```http
Authorization: Bearer tlq_...
```

- Схема проверяется буквально: префикс `Bearer ` (с пробелом), затем токен
  без пробелов по краям. Токен обязан начинаться с `tlq_`.
- Токен в query-параметре не принимается.
- Неизвестный, отозванный или истёкший токен → `401 unauthorized`
  (`Missing bearer token` или `Invalid or expired token`).
- Токен без нужного scope → `403 forbidden`
  (`Token is missing scope <scope>`).

Scopes не иерархичны: `ha:write` не даёт права на чтение, `ha:read` — на
запись. Допустимые значения: `ha:read`, `ha:write`, `capture:write`.

| Scope | Что разрешает |
| --- | --- |
| `ha:read` | `GET /household`, `GET /members/{id}/notifications`, `GET /lists`, `GET /lists/{id}/items`, `GET /items/{id}`, `GET /snapshot`, `GET /calendar`, `GET /search`, `GET /views`, `GET /views/{id}`, `GET /views/{id}/items`, `GET /shopping/categories`, `GET /shopping/stores`. |
| `ha:write` | `PATCH /members/{id}/notifications`, `POST/PATCH/DELETE` списков, позиций и сохранённых видов (`/views*`), `POST/PATCH/DELETE/PUT` категорий и магазинов покупок (`/shopping/*`), `POST /items/bulk*`, `complete`, `reopen`, `undo` позиции. |
| `capture:write` | Все `/capture` и `/captures/*`. Не даёт доступа к спискам, позициям и видам. |

Компоненту нужен токен со всеми тремя scope, если он использует capture;
для read-only дашборда достаточно `ha:read`.

### 1.2 Заголовки запроса

| Заголовок | Где обязателен | Правила |
| --- | --- | --- |
| `Authorization` | Всегда | `Bearer <token>`. |
| `Content-Type` | Тела с JSON (`PATCH /members/{id}/notifications`, `POST /lists`, `PATCH /lists/{id}`, `POST /lists/{id}/items`, `PATCH /items/{id}`, `POST /items/bulk`, `POST /views`, `PATCH /views/{id}`, `POST/PATCH/PUT /shopping/*`, `POST /capture`), а также непустые тела `OptionalApiJson` (`DELETE /items/{id}`, `POST /items/{id}/{complete,reopen,undo}`, `POST /items/bulk/{id}/undo`, `POST /captures/undo-last`) | Для обязательного JSON — `application/json` (параметры вроде `charset` допускаются axum). Для эндпоинтов с `OptionalApiJson`: пустое или состоящее только из ASCII-пробелов тело принимается при любом `Content-Type` или без него как отсутствие тела; непустое тело требует `application/json` или `application/<tchar>+json` (регистронезависимо, параметры вроде `charset` допустимы), иначе `415`. |
| `Idempotency-Key` | Нет; только `POST /capture` | 1..128 видимых ASCII-символов (`0x21..0x7E`, без пробелов). Пустой = без ключа. Несколько заголовков → `422`. |
| `X-Request-Id` | Нет | 1..128 символов `[A-Za-z0-9._:-]`. Валидное значение возвращается в ответе; невалидное заменяется сгенерированным UUIDv7. |

`If-Match`, `ETag`, `If-None-Match` **не реализованы**. Оптимистичная
блокировка передаётся полем `version` в теле (см. §1.5).

### 1.3 Заголовки ответа

| Заголовок | Когда | Значение |
| --- | --- | --- |
| `X-Request-Id` | Всегда | Идентификатор запроса. Он же `error.request_id` в теле ошибки. |
| `Retry-After` | `429`; `409` при незавершённом `Idempotency-Key` | Целое число секунд. |
| `Content-Type` | Ответы приложения с телом | `application/json`; у `204` тела нет. |

`request_id` также входит в каждое тело ошибки приложения. Клиенту
рекомендуется писать его в лог — по нему ищут запрос на сервере.

### 1.4 Формат ошибок

Ошибки приложения всегда имеют конверт:

```json
{
  "error": {
    "code": "conflict",
    "message": "Task was modified",
    "details": {
      "current_version": 4,
      "item": { "...": "полная карточка позиции" }
    },
    "request_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b"
  }
}
```

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `error.code` | string | нет | Машиночитаемый код из таблицы ниже. |
| `error.message` | string | нет | Английское сообщение для разработчика. |
| `error.details` | object | нет | Обычно `{}`; у части `409` содержит данные для восстановления. |
| `error.request_id` | string | да | Тот же id, что в `X-Request-Id`. |

Коды и HTTP-статусы, которые возвращает код:

| `code` | HTTP | Когда |
| --- | --- | --- |
| `validation_error` | `422` | Некорректные поля, даты, перечисления, UUID в теле capture/`OptionalApiJson` и query-параметрах, `version`, `actor_user_id`/`author_user_id`/`mine_for`, конфликт `mine_for` + `assignee_user_id`; невалидные элементы черновика; конфликт `Idempotency-Key`. |
| `unauthorized` | `401` | Нет токена, токен неизвестен/отозван/истёк. |
| `forbidden` | `403` | У токена нет требуемого scope. |
| `not_found` | `404` | Нет ресурса, чужой household, архивный список там, где он скрыт, выключенный capture, неизвестный маршрут. |
| `conflict` | `409` | Несовпадение `version`, состояние черновика/capture, лимит списков, дубль имени, удаление/архивирование списка по умолчанию, занятый `Idempotency-Key`. |
| `gone` | `410` | Подтверждение черновика старше TTL (15 минут). |
| `rate_limited` | `429` | Лимит частоты capture или исчерпанная суточная квота LLM в режиме `draft`. |
| `internal_error` | `500` | Ошибка БД/внутренняя ошибка. |
| `service_unavailable` | `503` | LLM не настроена/недоступна, предохранитель открыт, квота исчерпана там, где fallback запрещён. |
| `payload_too_large` | `413` | Тело `POST /capture` или `POST /captures/undo-last` больше 16 КиБ, либо тело эндпоинта с `OptionalApiJson` (`DELETE /items/{id}`, `POST /items/{id}/{complete,reopen,undo}`) больше стандартного лимита axum (2 МиБ). |
| `unsupported_media_type` | `415` | Нет `Content-Type: application/json` (или `application/<tchar>+json` для `OptionalApiJson`) либо он неверен — на `POST /capture` и при непустом теле `POST /captures/undo-last`, `DELETE /items/{id}`, `POST /items/{id}/{complete,reopen,undo}`. |
| `method_not_allowed` | `405` | Метод не поддерживается маршрутом. |

Детали `409`, значимые для клиента:

| Ситуация | `details` |
| --- | --- |
| `PATCH /items/{id}` с устаревшей `version` | `{"current_version": <int>, "item": <полная карточка ItemResponse>}`. |
| `POST /items/{id}/complete` или `/reopen` с неверной `version` | То же: `{"current_version": <int>, "item": <полная карточка ItemResponse>}`. |
| `POST /items/{id}/undo`: окно истекло | `{"event_id": "<uuid>", "created_at": "<RFC 3339>"}`. |
| Остальные `409` | `{}`. |

**Ошибки уровня фреймворка.** Не все отказы проходят через конверт:

- на маршрутах с `Path<Uuid>` (`/lists/{id}`, `GET/DELETE /items/{id}`,
  `/items/{id}/{complete,reopen,undo}`, `/captures/{id}/*`) невалидный UUID в
  пути → `400` с текстовым телом (axum `Path` rejection), без `error.code`;
- битый JSON или неверные типы в теле `POST /lists` и `PATCH /lists/{id}` →
  `400`/`415`/`422` с текстовым телом axum (`Json` rejection), без конверта;
- на `POST /capture`, `PATCH /members/{id}/notifications`, `POST /views`,
  `PATCH /views/{id}`, `POST /items/bulk`, `POST /lists/{id}/items`,
  `PATCH /items/{id}`, `POST/PATCH/PUT /shopping/*` (`ApiJson`) и на
  эндпоинтах с `OptionalApiJson` (`POST /captures/undo-last`,
  `DELETE /items/{id}`, `POST /items/{id}/{complete,reopen,undo}`,
  `POST /items/bulk/{id}/undo`) отказы тела перехвачены и всегда отдают единый
  JSON-конверт `{"error": ...}`:
  - битый JSON, невалидный тип/UUID или неизвестное поле (там, где включён
    `deny_unknown_fields`: `CaptureRequest`, `UndoLastRequest`,
    `UpdateMemberNotificationsRequest`, `UpdateSavedViewRequest`,
    `BulkRequest`, `BulkOperationDto` и все DTO `/api/v1/shopping/*`; на
    `CreateItemRequest` и `UpdateItemRequest` `deny_unknown_fields` намеренно
    **не** включён для обратной совместимости) → `422 validation_error`;
  - непустое тело без `application/json` (или `application/<tchar>+json`
    для `OptionalApiJson`) → `415 unsupported_media_type`;
  - превышение лимита тела (`16 КиБ` на `POST /capture` и
    `POST /captures/undo-last`; стандартный лимит axum `2 МиБ` на
    `/members/{id}/notifications`, `/items/*`, `/lists/{id}/items`, `/views*`
    и `/shopping/*`) → `413 payload_too_large`.
- на маршрутах `/api/v1/members/{id}/notifications`, `/api/v1/views/{id}`,
  `/api/v1/views/{id}/items`, `/api/v1/items/bulk/{id}/undo`,
  `GET/POST /api/v1/lists/{id}/items`, `PATCH /api/v1/items/{id}` и
  `/api/v1/shopping/{categories,stores}/{id}*` невалидный UUID в пути `{id}`
  разбирается вручную (`Path<String>` + `parse_uuid`) и отдаёт JSON-конверт
  `422 validation_error`, а не `400` с текстовым телом; проверка scope
  (`AuthContext` + `require_read` / `WriteAuth`) на них выполняется **до**
  разбора пути, query-параметров и тела (`403` раньше `422`/`415`/`413`).

Клиенту стоит обрабатывать оба варианта: наличие `error.code` и «сырой»
текст с 4xx.

### 1.5 Версии и оптимистичная блокировка

- `version` есть только у позиции (`items`), не у списка.
- Новая позиция создаётся с `version = 1`.
- Любая мутация позиции увеличивает `version` на 1 и обновляет `updated_at`:
  `PATCH`, `complete`, `reopen`, `DELETE`, `undo`, а также каскадное удаление
  позиций при `DELETE /lists/{id}`, — кроме `PATCH` без фактических изменений
  (см. ниже).
- `PATCH /items/{id}` требует `version` в теле. Несовпадение → `409 conflict`
  с `details.current_version` и полной карточкой в `details.item`.
- `PATCH /items/{id}` без фактических изменений возвращает `200` с текущей
  позицией: `version` и `updated_at` не меняются, событие не создаётся.
  Проверка `version` выполняется раньше определения no-op, поэтому такой
  `PATCH` с устаревшей `version` даёт `409 conflict`, а не `200`.
- `complete` и `reopen` принимают `version` необязательно: если передана и не
  совпала — `409`; если не передана — применяется к текущему состоянию.
- Списки версии не имеют: `PATCH /lists/{id}` — last write wins.
- Повторная операция, которая уже применена, идемпотентна и возвращает `200`
  с текущей позицией (`complete` завершённой, `reopen` открытой,
  `DELETE` уже удалённой — `204`).
- У повторяющейся задачи `complete` с актуальной `version` записывает
  выполнение текущего вхождения, даже если задачу уже выполняли, а её срок в
  будущем (например, выполнение заранее). Повтор с прежней `version` даёт
  `409`; повтор без `version` после переноса срока идемпотентен.

### 1.6 Время, даты и timezone

| Понятие | Формат |
| --- | --- |
| Момент времени (`due_at`, `end_at`, `remind_at`, `completed_at`, `created_at`, `updated_at`, `server_time`, `next_since`, `expires_at`) | RFC 3339 в UTC: `2026-11-03T12:00:00Z`. На входе принимается и смещение (`2026-11-03T15:00:00+03:00`), сервер приводит к UTC. |
| Дата без времени (`due_date`, `end_date`, `until`, `anchor_date`, `start`/`end` all-day события) | `YYYY-MM-DD`. |
| Параметры `start`/`end`/`calendar_end`/`since` | `start`/`end`/`calendar_end` — `YYYY-MM-DD`; `since` — RFC 3339. |

- Все моменты времени в ответах — UTC с суффиксом `Z`.
- Доли секунды могут присутствовать: `Utc::now()` даёт до 9 знаков, значения
  из PostgreSQL — до 6. Клиент MUST принимать любой RFC 3339 (включая
  `2026-11-03T12:00:00.123456Z`) и передавать `next_since` обратно как есть,
  не переформатируя его.
- Границы календарных суток, «сегодня» и вседневные события считаются в
  timezone household (`households.timezone`, IANA). Timezone household
  приходит в `GET /household`.
- Повторения считаются по локальному настенному времени в
  `recurrence.timezone` (по умолчанию — timezone household). Переход DST не
  сдвигает локальное время серии.
- `due_at` и `due_date` взаимоисключающие: одновременно задать оба нельзя.
- У элемента списка `events` поля `due_at`/`due_date` означают начало события,
  а конец хранится в `end_at`/`end_date`; `end_date` включительный. У задачи
  `due_*` — по-прежнему срок, `end_*` у неё нет (см. §4).

### 1.7 Идентификаторы

- Все id — UUID в строковом виде (в коде генерируются UUIDv7). Регистр в
  ответах — нижний.
- Невалидный UUID в пути даёт `422 validation_error` в JSON-конверте на
  маршрутах с `Path<String>` + `parse_uuid` (`GET/PATCH /members/{id}/notifications`,
  `GET/POST /lists/{id}/items`, `PATCH /items/{id}`, `/views/{id}*`,
  `/items/bulk/{id}/undo`, `/shopping/{categories,stores}/{id}*`) и `400`
  (текстовое тело axum) на остальных маршрутах, а не `404`.
- Невалидный UUID в теле `POST /capture`, `POST /captures/undo-last`,
  `POST /lists/{id}/items`, `PATCH /items/{id}`, `POST /items/bulk`,
  `PUT /shopping/*`, `DELETE /items/{id}`, `POST /items/{id}/{complete,reopen,undo}`
  и в query-параметрах `GET /lists/{id}/items`, `GET /search`, `GET /calendar`
  даёт `422 validation_error` в JSON-конверте (см. §1.4).

### 1.8 Перечисления и общие ограничения

| Перечисление | Значения |
| --- | --- |
| `ListKind` | `tasks`, `shopping`, `checklist`, `events` |
| `ItemStatus` | `open`, `done` |
| `ItemPriority` | `low`, `normal`, `high`, `urgent` |
| `ItemSource` | `telegram`, `ha_todo`, `ha_voice`, `ha_automation`, `api`, `import` |
| `RecurrenceFreq` | `daily`, `weekly`, `monthly`, `yearly` |
| `MonthRule` | `anchor_day`, `last_day` |
| `ItemReminderMode` | `default`, `mute`, `custom` |
| `ReminderMinPriority` | `all`, `normal`, `high`, `urgent` |
| `DigestScope` | `all`, `mine` |

Ограничения текстовых полей (для `title`, `notes`, тегов, подзадач и названия
списка считаются символы Unicode после `trim` и удаления управляющих символов,
кроме `\n` и `\t`; `unit` только обрезается по краям):

| Поле | Ограничение |
| --- | --- |
| `title` позиции | 1..200, обязательное, не пустое после trim. |
| `notes` | 0..2000; пустая строка допустима. |
| `unit` | Обрезается до 16 символов; пустое значение заменяется на `шт`. |
| Тег | 1..32; приводится к нижнему регистру; дубликаты удаляются. |
| Тегов на позицию | Не более 10. |
| Подзадач | Не более 50; заголовок 1..200. |
| Название списка | 1..64. |
| Списков в household | Не более 20 (включая списки по умолчанию и архивные). |
| Название категории / магазина покупок | 1..64; уникально в household без учёта регистра. |
| Категорий / магазинов покупок в household | Не более 50 категорий и не более 20 магазинов. |
| Смещения напоминаний (`reminder_offsets`, `task_reminder_offsets`, `event_reminder_offsets`) | `5..=10080` мин (до 7 дней), до `3` уникальных значений (сортируются по убыванию); legacy `lead_minutes` — `5..=1440` мин. |
| Повторы просроченных задач (`overdue_repeat_hours`, `overdue_repeat_max`) | Интервал `4 \| 12 \| 24` ч; макс. повторов `1..=3`. |
| `text` capture | 1..`CAPTURE_MAX_TEXT_CHARS` (по умолчанию 2000; конфиг допускает 100..2000). |

Неизвестные поля в теле `POST/PATCH` списков и позиций (`CreateItemRequest`,
`UpdateItemRequest`), а также `DELETE /items/{id}` и
`POST /items/{id}/{complete,reopen,undo}` (`VersionRequest`, `ActorRequest`)
**игнорируются** `serde` без ошибки (структуры без `deny_unknown_fields`).
В теле `PATCH /members/{id}/notifications` (`UpdateMemberNotificationsRequest`),
`POST /capture` (`CaptureRequest`), `POST /captures/undo-last`
(`UndoLastRequest`), `PATCH /views/{id}` (`UpdateSavedViewRequest`),
`POST /items/bulk` (`BulkRequest`, `BulkOperationDto`) и всех запросов
`/api/v1/shopping/*` включён `#[serde(deny_unknown_fields)]`: любое неизвестное
поле даёт `422 validation_error`.

## 2. Household

### `GET /api/v1/household`

Scope: `ha:read`. Параметров нет.

Ответ `200`:

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `household.id` | uuid | нет | Идентификатор household. |
| `household.name` | string | нет | Название. |
| `household.timezone` | string | нет | IANA timezone, например `Europe/Moscow`. |
| `household.created_at` | string | нет | RFC 3339 UTC. |
| `household.updated_at` | string | нет | RFC 3339 UTC. |
| `household.deleted_at` | string | да | В ответе всегда `null` (удалённый household даёт `404`). |
| `members` | array | нет | Активные участники (`deleted_at IS NULL`). |
| `members[].id` | uuid | нет | Идентификатор участника. |
| `members[].household_id` | uuid | нет | Household. |
| `members[].telegram_user_id` | integer | нет | Telegram user id. |
| `members[].telegram_chat_id` | integer | нет | Telegram chat id. |
| `members[].display_name` | string | нет | Отображаемое имя. |
| `members[].username` | string | да | Telegram username. |
| `members[].role` | string | нет | `owner` или `member`. |
| `members[].timezone` | string | да | Личный IANA timezone. |
| `members[].settings` | object | нет | Произвольный JSON настроек уведомлений (по умолчанию `{}`). |
| `members[].created_at` | string | нет | RFC 3339 UTC. |
| `members[].updated_at` | string | нет | RFC 3339 UTC. |
| `members[].deleted_at` | string | да | Всегда `null` в этом ответе. |

Порядок участников: `role`, `display_name`, `id`.

Пример:

```json
{
  "household": {
    "id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b",
    "name": "Семья",
    "timezone": "Europe/Moscow",
    "created_at": "2026-10-01T08:00:00Z",
    "updated_at": "2026-10-01T08:00:00Z",
    "deleted_at": null
  },
  "members": [
    {
      "id": "019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f",
      "household_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b",
      "telegram_user_id": 100000001,
      "telegram_chat_id": 100000001,
      "display_name": "Алексей",
      "username": "alexey",
      "role": "owner",
      "timezone": "Europe/Moscow",
      "settings": {},
      "created_at": "2026-10-01T08:00:00Z",
      "updated_at": "2026-10-01T08:00:00Z",
      "deleted_at": null
    }
  ]
}
```

Коды: `200`; `401`; `403`; `404` (household удалён); `500`.

## 3. Списки

### Объект `List`

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `id` | uuid | нет | Идентификатор. |
| `household_id` | uuid | нет | Household. |
| `kind` | string | нет | `tasks`, `shopping`, `checklist`, `events`. |
| `name` | string | нет | Название. |
| `is_default` | boolean | нет | Список по умолчанию своего `kind`. |
| `is_archived` | boolean | нет | Архивирован. |
| `position` | integer | нет | Порядок в меню. |
| `created_at` | string | нет | RFC 3339 UTC. |
| `updated_at` | string | нет | RFC 3339 UTC. |
| `deleted_at` | string | да | В ответах API всегда `null`: удалённые списки не возвращаются. |

`unique_id` для HA: `tasklerq:<household_uuid>:<list_uuid>`.

### `GET /api/v1/lists`

Scope: `ha:read`. Параметров нет.

Ответ `200` — JSON-массив объектов `List`, все неудалённые списки household,
включая архивные (`is_archived: true`). Порядок: `position`, `created_at`,
`id`.

```json
[
  {
    "id": "019a1b2c-5b6c-7d8e-9f00-1a2b3c4d5e6f",
    "household_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b",
    "kind": "tasks",
    "name": "Задачи",
    "is_default": true,
    "is_archived": false,
    "position": 0,
    "created_at": "2026-10-01T08:00:00Z",
    "updated_at": "2026-10-01T08:00:00Z",
    "deleted_at": null
  },
  {
    "id": "019a1b2c-6c7d-7e8f-9a0b-2b3c4d5e6f70",
    "household_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b",
    "kind": "shopping",
    "name": "Покупки",
    "is_default": true,
    "is_archived": false,
    "position": 1,
    "created_at": "2026-10-01T08:00:00Z",
    "updated_at": "2026-10-01T08:00:00Z",
    "deleted_at": null
  }
]
```

Коды: `200`; `401`; `403`; `500`.

### `POST /api/v1/lists`

Scope: `ha:write`. `Content-Type: application/json`.

Тело:

| Поле | Тип | Обязательно | Ограничения |
| --- | --- | --- | --- |
| `kind` | string | да | `shopping`, `checklist` или `events`. `tasks` отклоняется (`422`): список задач в household один и создаётся при онбординге. |
| `name` | string | да | 1..64 символа; уникален в household без учёта регистра среди неудалённых списков. |

Список `events` — обычный список событий и входит в общий лимит 20 списков
household. Лимит 20 проверяется при создании пользователем; при превышении
ответ `409`.

```json
{"kind": "checklist", "name": "Дача"}
```

Ответ `201` — объект `List` (см. выше), например:

```json
{
  "id": "019a1b2c-7d8e-7f90-8a1b-3c4d5e6f7081",
  "household_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b",
  "kind": "checklist",
  "name": "Дача",
  "is_default": false,
  "is_archived": false,
  "position": 2,
  "created_at": "2026-10-31T10:00:00Z",
  "updated_at": "2026-10-31T10:00:00Z",
  "deleted_at": null
}
```

Пример создания списка событий:

```json
{"kind": "events", "name": "Школа"}
```

Ответ `201`:

```json
{
  "id": "019a1b2c-7e9f-7a0b-9c1d-4d5e6f7081a2",
  "household_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b",
  "kind": "events",
  "name": "Школа",
  "is_default": false,
  "is_archived": false,
  "position": 3,
  "created_at": "2026-10-31T10:05:00Z",
  "updated_at": "2026-10-31T10:05:00Z",
  "deleted_at": null
}
```

Коды:

| Код | Когда |
| --- | --- |
| `201` | Список создан. |
| `401` / `403` | Нет токена / нет `ha:write`. |
| `409` | Уже 20 списков (`household cannot have more than 20 lists`) или имя занято (`list with this name already exists`). |
| `422` | `kind=tasks` (`additional lists must have kind shopping, checklist or events`), пустое/длинное имя, битое тело. |
| `500` | Ошибка БД. |

### `PATCH /api/v1/lists/{id}`

Scope: `ha:write`. `Content-Type: application/json`.

Тело (все поля необязательны; `{}` допустим и обновляет `updated_at`):

| Поле | Тип | Nullable | Ограничения |
| --- | --- | --- | --- |
| `name` | string | да | 1..64; уникален без учёта регистра. `null` = не менять. |
| `is_archived` | boolean | да | `true` архивирует, `false` возвращает из архива. `null` = не менять. Список по умолчанию нельзя архивировать. |

```json
{"name": "Дача 2"}
```

Ответ `200` — обновлённый `List`.

Коды: `200`; `400` (невалидный UUID в пути); `401`; `403`; `404`
(нет/чужой/уже удалён); `409` (имя занято, `default list cannot be archived`);
`422` (пустое/длинное имя, битое тело); `500`.

После архивирования:
- список остаётся в `GET /lists` и в `snapshot.lists` с `is_archived: true`;
- `GET /lists/{id}/items` и `POST /lists/{id}/items` для него дают `404`;
- существующие позиции по-прежнему видны в `GET /items/{id}` и в снапшоте,
  но `PATCH /items/{id}` для них даёт `404` (см. §4.4).

### `DELETE /api/v1/lists/{id}`

Scope: `ha:write`. Тела нет.

Мягко удаляет список и все его неудалённые позиции: у позиций выставляются
`deleted_at = updated_at = now`, `version = version + 1`. Поэтому в следующем
инкрементальном снапшоте они придут в `deleted_item_ids`.

Ответ `204` без тела.

Коды: `204`; `400` (невалидный UUID в пути); `401`; `403`; `404`
(нет/чужой/уже удалён); `409` (`default list cannot be deleted`); `500`.

Повторный `DELETE` уже удалённого списка даёт `404`, а не `204`.

## 4. Позиции

### Объект `ItemResponse`

Все ответы с позицией — это `Item` с добавленным `subtask_progress`.

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `id` | uuid | нет | Идентификатор. |
| `household_id` | uuid | нет | Household. |
| `list_id` | uuid | нет | Список. |
| `title` | string | нет | Название. |
| `notes` | string | да | Описание. |
| `status` | string | нет | `open` или `done`. |
| `priority` | string | нет | `low`, `normal`, `high`, `urgent`. |
| `due_at` | string | да | RFC 3339 UTC; взаимоисключающе с `due_date`. У задачи — срок, у события — начало. |
| `due_date` | string | да | `YYYY-MM-DD`; взаимоисключающе с `due_at`. У задачи — срок, у события — начало (вседневное). |
| `end_at` | string | да | RFC 3339 UTC, конец события со временем. Только для `events`, у остальных `null`. |
| `end_date` | string | да | `YYYY-MM-DD`, последний день вседневного события **включительно**. Только для `events`, у остальных `null`. В ответе календаря превращается в исключающий конец (см. §6). |
| `assignee_user_id` | uuid | да | Активный участник household. |
| `created_by_user_id` | uuid | да | Автор; заполняется при передаче `actor_user_id` в `POST /lists/{id}/items` или `author_user_id` в `POST /capture`, иначе `null`. |
| `source` | string | нет | `telegram`, `ha_todo`, `ha_voice`, `ha_automation`, `api`, `import`. |
| `capture_id` | uuid | да | Capture, создавший позицию. |
| `completed_at` | string | да | RFC 3339 UTC. |
| `completed_by_user_id` | uuid | да | Кто завершил; заполняется при передаче `actor_user_id` в `complete`, иначе `null`. |
| `quantity` | number | да | Количество; только для `shopping`/`checklist`, иначе `null`. |
| `unit` | string | да | Единица; только для `shopping`/`checklist`, иначе `null`. |
| `category_id` | uuid | да | Категория (отдел) покупки; только для `shopping`, у остальных видов `null`. |
| `reminder_mode` | string | нет | Режим напоминаний: `default`, `mute` или `custom`. Для `shopping`/`checklist` всегда `default`. |
| `reminder_offsets` | array[integer] | да | Индивидуальные смещения напоминаний в минутах (`1..=3` уникальных значения `5..=10080`, отсортированы по убыванию); не `null` только при `reminder_mode = "custom"`. |
| `remind_at` | string | да | RFC 3339 UTC, разовое напоминание в точное время (для `tasks`, включая задачи без срока, и `events`; `null` при `reminder_mode = "mute"` и на `shopping`/`checklist`). |
| `position` | integer | нет | Порядок в списке. |
| `version` | integer | нет | Версия для оптимистичной блокировки. |
| `recurrence` | object | да | Правило повторения (см. ниже) или `null`. |
| `created_at` | string | нет | RFC 3339 UTC. |
| `updated_at` | string | нет | RFC 3339 UTC. |
| `deleted_at` | string | да | В обычных ответах `null`; не `null` только в ответе `POST /items/{id}/undo`, если отменено создание. |
| `tags` | array | нет | Массив тегов. |
| `tags[].id` | uuid | нет | Идентификатор тега. |
| `tags[].household_id` | uuid | нет | Household. |
| `tags[].name` | string | нет | Имя в нижнем регистре. |
| `tags[].created_at` | string | нет | RFC 3339 UTC. |
| `subtasks` | array | нет | Массив подзадач. |
| `subtasks[].id` | uuid | нет | Идентификатор. |
| `subtasks[].item_id` | uuid | нет | Родительская позиция. |
| `subtasks[].title` | string | нет | Название. |
| `subtasks[].status` | string | нет | `open` или `done`. |
| `subtasks[].position` | integer | нет | Порядок. |
| `subtasks[].created_at` | string | нет | RFC 3339 UTC. |
| `subtasks[].completed_at` | string | да | RFC 3339 UTC. |
| `subtask_progress.done` | integer | нет | Выполнено подзадач. |
| `subtask_progress.total` | integer | нет | Всего подзадач. |

Объект `recurrence`:

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `freq` | string | нет | `daily`, `weekly`, `monthly`, `yearly`. |
| `interval` | integer | нет | 1..365. |
| `byweekday` | array[integer] | нет | Дни недели ISO 1..7 (пн=1); только для `weekly`, иначе `[]`. |
| `until` | string | да | `YYYY-MM-DD`, конец серии включительно. |
| `timezone` | string | нет | IANA timezone правила. |
| `anchor_date` | string | нет | `YYYY-MM-DD`, якорь серии. |
| `month_rule` | string | да | `anchor_day`/`last_day`; только для `monthly`, иначе `null`. |
| `occurrence_date` | string | да | `YYYY-MM-DD`, дата правила, которую занимает перенесённое вхождение; `null` — срок стоит на своей дате правила. Только для чтения: `PATCH`/`POST` его не принимают. |
| `occurrence_time` | string | да | `HH:MM:SS`, локальное время серии в `recurrence.timezone` при заданной `occurrence_date`; `null` — вседневная серия. Только для чтения: `PATCH`/`POST` его не принимают. |

Пример `ItemResponse`:

```json
{
  "id": "019a1b2c-8e9f-7a0b-9c1d-4d5e6f708192",
  "household_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b",
  "list_id": "019a1b2c-5b6c-7d8e-9f00-1a2b3c4d5e6f",
  "title": "Оплатить интернет",
  "notes": "До 18:00",
  "status": "open",
  "priority": "high",
  "due_at": "2026-11-05T15:00:00Z",
  "due_date": null,
  "end_at": null,
  "end_date": null,
  "assignee_user_id": "019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f",
  "created_by_user_id": null,
  "source": "ha_todo",
  "capture_id": null,
  "completed_at": null,
  "completed_by_user_id": null,
  "quantity": null,
  "unit": null,
  "category_id": null,
  "reminder_mode": "default",
  "reminder_offsets": null,
  "remind_at": null,
  "position": 3,
  "version": 2,
  "recurrence": {
    "freq": "monthly",
    "interval": 1,
    "byweekday": [],
    "until": null,
    "timezone": "Europe/Moscow",
    "anchor_date": "2026-11-05",
    "month_rule": "anchor_day",
    "occurrence_date": null,
    "occurrence_time": null
  },
  "created_at": "2026-10-20T09:00:00Z",
  "updated_at": "2026-10-31T09:30:00Z",
  "deleted_at": null,
  "tags": [
    {
      "id": "019a1b2c-9f0a-7b1c-8d2e-5e6f708192a3",
      "household_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b",
      "name": "финансы",
      "created_at": "2026-10-20T09:00:00Z"
    }
  ],
  "subtasks": [
    {
      "id": "019a1b2c-a0b1-7c2d-9e3f-6f708192a3b4",
      "item_id": "019a1b2c-8e9f-7a0b-9c1d-4d5e6f708192",
      "title": "Проверить счёт",
      "status": "open",
      "position": 0,
      "created_at": "2026-10-20T09:00:00Z",
      "completed_at": null
    }
  ],
  "subtask_progress": {"done": 0, "total": 1}
}
```

### 4.1 `GET /api/v1/lists/{id}/items`

Scope: `ha:read` (проверяется через `AuthContext` + `require_read` **до**
разбора пути и query-параметров). Невалидный UUID `{id}` отдаёт JSON-конверт
`422 validation_error` (`Path<String>` + `parse_uuid`).

Query-параметры (разбираются через `RawQuery`; неизвестные ключи игнорируются):

| Параметр | Тип | Обязателен | Описание |
| --- | --- | --- | --- |
| `sort` | string | нет | `default` (по умолчанию, для обратной совместимости с `tasklerq-ha`), `category` (по `shopping_categories.position`) или `store` (по порядку отделов магазина `store_id`). Значения `category` и `store` допустимы **только** для списков вида `shopping`. |
| `store_id` | uuid | только при `sort=store` | Идентификатор магазина household. Обязателен при `sort=store` и запрещён при `sort=default`/`category` (`422`). |

Ответ `200`:

```json
{"items": []}
```

Элементы массива — объекты `ItemResponse` (пример выше).

Порядок:

- `sort=default`: открытые (`open`) раньше завершённых (`done`), затем
  `position`, `created_at`, `id`;
- `sort=category`: открытые сверху, отсортированные по
  `shopping_categories.position` (позиции без категории — в конце открытых),
  затем завершённые плоским списком по `position`, `created_at`, `id`;
- `sort=store&store_id=<uuid>`: открытые сверху — сначала отделы из порядка
  магазина (`shopping_store_categories.position`), затем остальные отделы
  household по `shopping_categories.position`, затем «Без категории»; внизу —
  завершённые плоским списком.

Коды: `200`; `401`; `403` (до разбора пути/параметров); `404` (список не
существует, чужой, удалён или архивирован; либо чужой/несуществующий
`store_id`); `422` (невалидный UUID `{id}` или `store_id`, дубликат `sort` или
`store_id`, неизвестное значение `sort`, `sort=store` без `store_id`,
`store_id` при `sort != store`, либо `sort != default` для не-`shopping`
списка); `500`.

### 4.2 `POST /api/v1/lists/{id}/items`

Scope: `ha:write` (`WriteAuth` проверяется **до** разбора пути и тела).
`Content-Type: application/json` (`ApiJson<CreateItemRequest>` без
`deny_unknown_fields` ради совместимости с внешними клиентами; ошибки тела и
невалидный UUID `{id}` отдаются в JSON-конверте `422`/`415`/`413`). Время
запроса берётся из `state.now()`.

Тело:

| Поле | Тип | Обязательно | Ограничения |
| --- | --- | --- | --- |
| `title` | string | да | 1..200 символов. |
| `notes` | string | нет | 0..2000; `null` = без описания. |
| `priority` | string | нет | `low`/`normal`/`high`/`urgent`; по умолчанию `normal`. У события допустим только `normal`. |
| `due_at` | string | нет | RFC 3339; нельзя вместе с `due_date`. У события — начало. |
| `due_date` | string | нет | `YYYY-MM-DD`; нельзя вместе с `due_at`. У события — начало (вседневное). |
| `end_at` | string | нет | RFC 3339, конец события со временем. Только для `events` вместе с `due_at`; должен быть позже начала, длительность не больше 366 дней. |
| `end_date` | string | нет | `YYYY-MM-DD`, последний день вседневного события **включительно**. Только для `events` вместе с `due_date`; не раньше начала, длительность не больше 366 дней. |
| `assignee_user_id` | uuid | нет | Должен быть активным участником household, иначе `422`. |
| `quantity` | number | нет | Только для `shopping`/`checklist`: `> 0`, `<= 9999.999`, не более 3 знаков после запятой; по умолчанию `1`. Для `tasks` игнорируется, у события отклоняется (`422`). |
| `unit` | string | нет | Только для `shopping`/`checklist`: до 16 символов; по умолчанию `шт`. Для `tasks` игнорируется, у события отклоняется (`422`). |
| `category_id` | uuid \| null | нет (`Field<Uuid>`) | Только для `shopping`: **опущено** → автокатегоризация по памяти household (`shopping_category_memory`), иначе `null`; **`null`** → создать без категории, без автокатегоризации и без изменения памяти; **`<uuid>`** → явный отдел household (проверяется через `FOR KEY SHARE`, иначе `422`) и обучение памяти household. Для `checklist`, `tasks` и `events` непустое значение отклоняется (`422`). |
| `tags` | array[string] | нет | До 10 тегов, каждый 1..32; приводится к нижнему регистру, дубликаты удаляются. По умолчанию `[]`. |
| `subtasks` | array[object] | нет | До 50; элемент `{"title": string 1..200, "status"?: "open"\|"done"}`; `status` по умолчанию `open`. У события непустой список отклоняется (`422`). |
| `recurrence` | object | нет | Только для списков `tasks` и `events`; поля — как у `recurrence` в ответе, но `interval`, `byweekday`, `until`, `timezone`, `anchor_date`, `month_rule` необязательны. |
| `source` | string | нет | `ItemSource`; по умолчанию `api`. Компонент для `todo`-сущности передаёт `ha_todo`. Записывается в `items.source`, а также задаёт `actor_type` события: `ha_voice` → `voice`, все прочие значения → `home_assistant` (даже при `actor_user_id = null`). |
| `actor_user_id` | uuid | нет | Активный участник household, от имени которого создаётся позиция (записывается в `created_by_user_id` и `item_events.actor_user_id`). Проверяется через `ensure_active_member`: чужой, удалённый или несуществующий UUID → `422`. |
| `reminder_mode` | string | нет | `ItemReminderMode` (`default`, `mute`, `custom`; по умолчанию `default`). Строгий разбор enum: любая опечатка (например, `"muted"`) → `422`. На `shopping`/`checklist` значение отличное от `default` → `422`. |
| `reminder_offsets` | array[integer] | нет | Индивидуальные смещения в минутах: обязательно `1..=3` уникальных значения в `5..=10080` при `reminder_mode = "custom"` (сортируются по убыванию); при `default`/`mute` и на `shopping`/`checklist` запрещено (`422`). |
| `remind_at` | string | нет | RFC 3339, разовое напоминание в точное время (приводится к UTC). Допустимо для `tasks` (включая задачи **без срока**) и `events` при `reminder_mode = "default" \| "custom"`; при `mute` и на `shopping`/`checklist` → `422`. |

Правила `recurrence` на входе:

| Поле | Обязательно | Ограничения |
| --- | --- | --- |
| `freq` | да | `daily`, `weekly`, `monthly`, `yearly`. |
| `interval` | нет | 1..365; по умолчанию 1. |
| `byweekday` | нет | Для `weekly` — минимум один день 1..7; для остальных должен быть пустым. |
| `until` | нет | `YYYY-MM-DD`; не раньше `anchor_date` и не позже чем через 60 месяцев от неё. |
| `timezone` | нет | IANA; по умолчанию timezone household. |
| `anchor_date` | нет | `YYYY-MM-DD`; по умолчанию `due_date`/дата `due_at` или сегодня в timezone household. |
| `month_rule` | нет | `anchor_day`/`last_day`; только для `monthly`; по умолчанию `anchor_day`. |

Поля `occurrence_date` и `occurrence_time` в ответе — только для чтения. Во
входе `POST`/`PATCH` они не принимаются и игнорируются, как другие неизвестные
поля: слот выставляется только переносом текущего вхождения.

Если у повторяющейся позиции не задан срок, сервер вычисляет первое вхождение
(вседневную дату) не раньше сегодня. `last_day` приводит `due_date` к
последнему дню месяца.

Правила события (список `kind=events`):

- `due_at` или `due_date` — начало события, оно обязательно. Событие без начала
  не создаётся.
- Конец — только того же вида, что начало: `end_at` при `due_at`, `end_date`
  при `due_date`. Одновременно `end_at` и `end_date` передавать нельзя.
- `end_date` — последний день события включительно: `2027-03-05`..`2027-03-10`
  занимает шесть дней. В календаре такой конец отдаётся как `2027-03-11` (см.
  §6).
- Длительность — не больше 366 дней; конец со временем должен быть строго
  позже начала, вседневный конец — не раньше начала.
- `priority` у события всегда `normal`; `quantity`, `unit` и непустые
  `subtasks` отклоняются.
- Повторение разрешено; каждое вхождение сохраняет длительность события.
- Конец задаётся только у события: у задачи, покупки и пункта чек-листа любой
  `end_*` даёт `422`.

Пример события со временем (смещение `+03:00` сервер приводит к UTC):

```json
{
  "title": "Маникюр",
  "due_at": "2026-11-11T14:00:00+03:00",
  "end_at": "2026-11-11T15:30:00+03:00"
}
```

Ответ `201` (фрагмент `ItemResponse`):

```json
{
  "id": "019a1b2c-a1b2-7c3d-8e4f-5e6f708192a3",
  "list_id": "019a1b2c-7d8e-7f90-8a1b-3c4d5e6f7081",
  "title": "Маникюр",
  "status": "open",
  "priority": "normal",
  "due_at": "2026-11-11T11:00:00Z",
  "due_date": null,
  "end_at": "2026-11-11T12:30:00Z",
  "end_date": null,
  "quantity": null,
  "unit": null,
  "version": 1
}
```

Пример многодневного вседневного события:

```json
{"title": "Отпуск", "due_date": "2027-03-05", "end_date": "2027-03-10"}
```

Ответ `201` содержит `"due_date": "2027-03-05"` и
`"end_date": "2027-03-10"`.

Пример ошибки — событие без начала:

```json
{"title": "Без начала"}
```

Ответ `422`:

```json
{
  "error": {
    "code": "validation_error",
    "message": "an event must have due_at or due_date",
    "details": {},
    "request_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b"
  }
}
```

При передаче `actor_user_id` (здесь и на всех мутациях §4.4–§4.8) роль
интеграционного актора остаётся `owner` (доверенный API-токен не получает
`403`), но записанные `created_by_user_id`/`completed_by_user_id` и
`item_events.actor_user_id` влияют на права удаления и `can_undo` для
участников с ролью `member` в Telegram: удалить чужую позицию или отменить
чужое действие другой `member` в Telegram не может (только сам участник или
`owner`).

Ответ `201` — созданный `ItemResponse`.

Коды: `201`; `401`; `403` (до разбора пути/тела); `404` (список не существует,
чужой, удалён или архивирован); `413`; `415`; `422` (JSON-конверт: невалидный
UUID `{id}`, битое тело, валидация); `500`.

Причины `422` (`validation_error`, `message` — как в коде):

| Причина | `message` |
| --- | --- |
| Событие без начала | `an event must have due_at or due_date` |
| Конец и начало разного вида | `end_at requires due_at`, `end_date requires due_date` |
| Одновременно `end_at` и `end_date` | `end_at and end_date are mutually exclusive` |
| Конец раньше начала / нулевая длительность | `event end must be after its start`, `event end must not be before its start` |
| Длительность больше 366 дней | `event duration must be at most 366 days` |
| Конец у не-события | `end_at and end_date are only allowed for events` |
| Приоритет события не `normal` | `an event priority must be normal` |
| Количество/единица у события | `quantity and unit are not supported for events` |
| Подзадачи у события | `subtasks are not supported for events` |
| Повторение в `shopping`/`checklist` | `recurrence is only allowed for task and event lists` |
| `due_at` и `due_date` сразу | `due_at and due_date are mutually exclusive` |
| Чужой исполнитель | `assignee must be an active member of the household` |
| Чужой/удалённый `actor_user_id` | `actor_user_id is not an active household member` |
| `category_id` у не-`shopping` списка | `category_id is only allowed for shopping lists` |
| Чужой/несуществующий `category_id` | `category does not belong to household` |
| Напоминания на `shopping`/`checklist` | `reminders are only allowed for task and event lists` |
| `reminder_offsets` без `custom` | `reminder_offsets is only allowed when reminder_mode is custom` |
| `mute` вместе с `reminder_offsets` или `remind_at` | `reminder_offsets and remind_at are not allowed when reminder_mode is mute` |
| `custom` без `reminder_offsets` | `reminder_offsets is required when reminder_mode is custom` |
| Неверные смещения (`[]`, `> 3`, вне `5..=10080`, дубликаты) | `reminder_offsets must contain between 1 and 3 offsets`, `reminder_offsets values must be between 5 and 10080 minutes`, `reminder_offsets must not contain duplicate values` |
| Пустое название | `title must not be empty` |

### 4.3 `GET /api/v1/items/{id}`

Scope: `ha:read`. Параметров нет. Ответ `200` — `ItemResponse`.

Коды: `200`; `400` (невалидный UUID в пути); `401`; `403`; `404` (нет, чужой
или мягко удалён); `500`.

Позиция архивного списка по этому маршруту **доступна** (`200`): проверка
архива есть только у операций со списком и у `PATCH`.

### 4.4 `PATCH /api/v1/items/{id}`

Scope: `ha:write` (`WriteAuth` проверяется **до** разбора пути и тела).
`Content-Type: application/json` (`ApiJson<UpdateItemRequest>` без
`deny_unknown_fields` ради совместимости; ошибки тела и невалидный UUID `{id}`
отдаются в JSON-конверте `422`/`415`/`413`). Время запроса берётся из
`state.now()`.

Тело:

| Поле | Тип | Nullable | Семантика |
| --- | --- | --- | --- |
| `version` | integer | нет | Обязательна. Ожидаемая текущая версия. |
| `title` | string | да | 1..200. `null` игнорируется (очистить название нельзя). |
| `notes` | string | да | 0..2000. `null` очищает. |
| `priority` | string | да | `low`/`normal`/`high`/`urgent`. `null` игнорируется. У события допустим только `normal`. |
| `due_at` | string | да | RFC 3339. `null` очищает `due_at`. У события — начало. |
| `due_date` | string | да | `YYYY-MM-DD`. `null` очищает `due_date`. У события — начало (вседневное). |
| `end_at` | string | да | RFC 3339, конец события со временем. `null` очищает. Только для `events` вместе с `due_at`. |
| `end_date` | string | да | `YYYY-MM-DD`, последний день вседневного события включительно. `null` очищает. Только для `events` вместе с `due_date`. |
| `assignee_user_id` | uuid | да | `null` снимает исполнителя; значение проверяется на активного участника. |
| `quantity` | number | да | `null` → `1`; только для `shopping`/`checklist`, для `tasks` игнорируется, у события отклоняется. |
| `unit` | string | да | `null` → `шт`; только для `shopping`/`checklist`, для `tasks` игнорируется, у события отклоняется. |
| `category_id` | uuid | да (`Field<Uuid>`) | Только для `shopping`: **опущено** → без изменений (правка опечатки в `title` сохраняет отдел); **`null`** → сброс `category_id` и удаление правила из `shopping_category_memory` (даже если у позиции уже `category_id = null`); **`<uuid>`** → явный отдел household (проверяется через `FOR KEY SHARE`) и обучение памяти household. Для `checklist`, `tasks` и `events` непустое значение → `422`. |
| `tags` | array[string] | да | Заменяет весь набор тегов. `null` игнорируется. |
| `subtasks` | array[object] | да | Заменяет весь набор подзадач. `null` игнорируется; у события непустой набор отклоняется. |
| `recurrence` | object | да | `null` удаляет повторение; объект заменяет правило. Только для `tasks` и `events`. |
| `list_id` | uuid | да | Перенос в другой список того же `kind`; целевой список должен быть неудалённым и неархивным. `null` игнорируется. |
| `actor_user_id` | uuid | да | Активный участник household, от имени которого выполняется изменение (записывается в `item_events.actor_user_id`). `null` или отсутствие — системный актор без участника. Проверяется через `ensure_active_member` **до** поиска позиции и проверки `version` (чужой/удалённый/несуществующий UUID → `422`). |
| `source` | string | да | `ItemSource`. Задаёт только `actor_type` события (`ha_voice` → `voice`, все прочие значения или отсутствие → `home_assistant`, даже при `actor_user_id = null`) и **не меняет** сохранённый `items.source`. |
| `reminder_mode` | string | да (`Field<ItemReminderModeInput>`) | `default`, `mute`, `custom` (строгий разбор enum: опечатка → `422`). `null` трактуется как сброс в `default`. На `shopping`/`checklist` не-дефолтное значение → `422`. |
| `reminder_offsets` | array[integer] | да (`Field<Vec<u16>>`) | Индивидуальные смещения (`1..=3` уникальных значения `5..=10080`, сортируются по убыванию). При `Custom → Default/Mute` с пропущенным полем очищается автоматически в `null`; явная передача значения вместе с `default`/`mute` → `422`. |
| `remind_at` | string | да (`Field<DateTime<Utc>>`) | RFC 3339 (приводится к UTC); `null` очищает. Разрешено для `tasks` (в т.ч. без срока) и `events` при `default`/`custom`. При смене на `mute` с пропущенным полем очищается автоматически в `null`; явная передача значения вместе с `mute` (или без `reminder_mode` на уже `mute`-элементе) → `422`. |

Важные правила:

- Нельзя передавать `due_at` и `due_date` одновременно, **даже как `null`**:
  если оба поля присутствуют в JSON, ответ `422`. Чтобы очистить срок,
  передайте `null` только для того поля, которое установлено.
- При установке одного из сроков второе поле очищается автоматически.
- `recurrence.occurrence_date` и `recurrence.occurrence_time` — только для
  чтения: во входе поля игнорируются, слот выставляется только переносом
  текущего вхождения.
- Если позиция лежит в архивном списке, `PATCH` даёт `404`.
- `complete`, `reopen`, `DELETE` и `undo` архивность списка не проверяют:
  для позиции архивного списка они работают.
- Перенос в список другого `kind` → `422` (`cannot move an item to a list of
  another kind`). Событие переносится только между списками `events`.
- У события начало меняют через `due_at`/`due_date`. Если `end_at`/`end_date`
  в том же запросе не переданы, конец сдвигается на ту же длительность; явно
  переданный конец (значение или `null`) применяется как есть. Смена вида
  начала при существующем конце другого вида → `422` (`end_at requires
  due_at` / `end_date requires due_date`).
- `end_*` у не-события → `422` (`end_at and end_date are only allowed for
  events`); невалидная длительность события — как в §4.2.
- Поля напоминаний (`reminder_mode`, `reminder_offsets`, `remind_at`)
  валидируются по итоговому состоянию элемента: на `shopping`/`checklist` любые
  не-дефолтные значения отклоняются `422`; при смене `custom → default/mute` с
  пропущенным `reminder_offsets` старые смещения очищаются автоматически (а при
  смене на `mute` с пропущенным `remind_at` очищается и `remind_at`); явная
  передача конфликтующего значения (или добавление `remind_at`/`reminder_offsets`
  к уже `mute`-элементу без смены `reminder_mode`) даёт `422`; все 3 поля
  участвуют в проверке no-op (`unchanged`).
- `PATCH` без фактических изменений (тело повторяет текущее состояние) даёт
  `200` и не меняет `version`/`updated_at`, но проверка `version` идёт первой:
  с устаревшей `version` такой запрос даёт `409` (см. §1.5).

Пример:

```json
{"version": 2, "title": "Оплатить интернет", "due_date": "2026-11-06"}
```

Ответ `200` — обновлённый `ItemResponse` с `version = 3`.

Пример переноса начала события без изменения длительности (было
`2026-11-11 14:00`..`15:30` +03:00):

```json
{"version": 1, "due_at": "2026-11-12T16:00:00+03:00"}
```

Ответ `200` содержит `"due_at": "2026-11-12T13:00:00Z"` и
`"end_at": "2026-11-12T14:30:00Z"` — конец сдвинут на те же два часа.

Коды: `200`; `401`; `403` (до разбора пути/тела); `404` (нет, чужой, удалён
или список архивный); `409` (несовпадение `version`, см. §1.4); `413`; `415`;
`422` (JSON-конверт: невалидный UUID `{id}`, битое тело, валидация, оба срока,
`end_*` вне события или не того вида, чужой исполнитель, чужой/удалённый
`actor_user_id`, чужой/недопустимый `category_id`, перенос в список другого
`kind`); `500`.

### 4.5 `DELETE /api/v1/items/{id}`

Scope: `ha:write`. Тело необязательно (`OptionalApiJson<ActorRequest>`):

```json
{"actor_user_id": "019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f", "source": "ha_voice"}
```

Правила тела (`OptionalApiJson`, см. §1.2 и §1.4):

- пустое или состоящее только из ASCII-пробелов тело принимается при любом
  `Content-Type` или без него как отсутствие тела;
- непустое тело требует `Content-Type: application/json` или
  `application/<tchar>+json` (иначе `415 unsupported_media_type` в
  JSON-конверте) и валидного JSON (иначе `422 validation_error` в
  JSON-конверте); превышение стандартного лимита тела axum (2 МиБ) →
  `413 payload_too_large` в JSON-конверте;
- `ActorRequest` **не использует** `#[serde(deny_unknown_fields)]`:
  неизвестные поля (например, ошибочное `author_user_id` вместо
  `actor_user_id`) игнорируются `serde` без ошибки (в отличие от
  `CaptureRequest` в §7.1 и `UndoLastRequest` в §7.5);
- проверка scope `ha:write` выполняется **после** извлечения тела
  `OptionalApiJson`, поэтому токен только с `ha:read` при битом теле,
  неверном `Content-Type` или превышении лимита получит `422`/`415`/`413`
  вместо `403` (в отличие от `POST /captures/undo-last`, где `CaptureAuth`
  проверяется до чтения тела).

| Поле | Тип | Обязательно | Описание |
| --- | --- | --- | --- |
| `actor_user_id` | uuid | нет | Активный участник household (`item_events.actor_user_id`). Проверяется через `ensure_active_member` **до** поиска позиции (чужой/удалённый/несуществующий UUID → `422`). |
| `source` | string | нет | `ItemSource`. Задаёт только `actor_type` (`ha_voice` → `voice`, все прочие значения или отсутствие → `home_assistant`, даже при `actor_user_id = null`) и **не меняет** `items.source`. |

Мягко удаляет позицию: `deleted_at = updated_at = now`, `version += 1`.
Роль интеграционного актора остаётся `owner` (API-токен не получает `403`),
а записанный `item_events.actor_user_id` влияет на `can_undo` для `member`
в Telegram. Ответ `204` без тела. Повторный вызов для уже удалённой позиции
тоже `204` (идемпотентно).

Коды: `204`; `400` (невалидный UUID в пути); `401`; `403`; `404`
(нет/чужой); `413` (тело > 2 МиБ); `415` (непустое тело без
`application/json`); `422` (битый JSON, невалидный/чужой/удалённый
`actor_user_id`); `500`.

После удаления `GET /items/{id}`, `PATCH`, `complete`, `reopen` дают `404`;
`undo` ещё может восстановить позицию.

### 4.6 `POST /api/v1/items/{id}/complete`

Scope: `ha:write`. Тело необязательно (`OptionalApiJson<VersionRequest>`):

```json
{"version": 2, "actor_user_id": "019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f", "source": "ha_voice"}
```

Правила пустого и непустого тела, конверта ошибок `413`/`415`/`422`,
отсутствия `#[serde(deny_unknown_fields)]` (неизвестные поля, например
`author_user_id`, игнорируются `serde` без ошибки) и порядка проверки scope
`ha:write` после `OptionalApiJson` — те же, что в §4.5.

| Поле | Тип | Обязательно | Описание |
| --- | --- | --- | --- |
| `version` | integer | нет | Если передана и не совпала — `409`. |
| `actor_user_id` | uuid | нет | Активный участник household (`completed_by_user_id` и `item_events.actor_user_id`). Проверяется через `ensure_active_member` **до** поиска позиции и проверки `version` (чужой/удалённый/несуществующий UUID → `422`). |
| `source` | string | нет | `ItemSource`. Задаёт только `actor_type` (`ha_voice` → `voice`, все прочие значения или отсутствие → `home_assistant`, даже при `actor_user_id = null`) и **не меняет** `items.source`. |

Поведение:

- Обычная позиция: `status = done`, `completed_at = now`,
  `completed_by_user_id = actor_user_id` (или `null`, если не передан),
  `version += 1`. Роль интеграционного актора остаётся `owner` (API-токен
  не получает `403`), а записанные `completed_by_user_id` и
  `item_events.actor_user_id` влияют на `can_undo` для `member` в Telegram.
- Уже завершённая: `200` с текущей позицией, `version` не меняется
  (идемпотентно).
- Повторяющаяся: завершение не ставит `done`, а переносит срок на следующее
  вхождение; `status` остаётся `open`, `completed_at` заполняется,
  `version += 1`. Если серия закончилась (`until`), позиция становится `done`.
  Поля `reminder_mode` и `reminder_offsets` при переходе на следующее
  вхождение сохраняются, а разовое `remind_at` сбрасывается в `null` (то же
  происходит при автопереходе повторяющегося события).
- Событие: `complete` отклоняется `422 validation_error` (`events cannot be
  completed or reopened`); событие не меняется.

Ответ `200` — `ItemResponse`.

Коды: `200`; `400`; `401`; `403`; `404` (нет/чужой/удалён); `409`
(несовпадение `version`; `details` — как в §1.4); `413` (тело > 2 МиБ);
`415` (непустое тело без `application/json`); `422` (событие, битый JSON,
невалидный/чужой/удалённый `actor_user_id`); `500`.

### 4.7 `POST /api/v1/items/{id}/reopen`

Scope: `ha:write`. Тело необязательно (`OptionalApiJson<VersionRequest>`):
те же поля `version`, `actor_user_id`, `source`, правила пустого/непустого
тела, конверт ошибок `413`/`415`/`422`, отсутствие `deny_unknown_fields`,
порядок проверки `actor_user_id` до поиска позиции и конфликта `version`,
неизменность `items.source`, роль `owner` и проверка scope `ha:write` после
`OptionalApiJson`, что в §4.5–§4.6.

Открывает завершённую позицию: `status = open`, восстанавливает `due_at` /
`due_date`, а также `reminder_mode`, `reminder_offsets` и `remind_at` из снимка
последнего завершения (если он есть), очищает
`completed_at`/`completed_by_user_id`, `version += 1`. Уже открытая позиция
возвращается без изменений (`200`, версия та же). Событие: `reopen`
отклоняется `422 validation_error` (`events cannot be completed or reopened`).

Ответ `200` — `ItemResponse`.

Коды: `200`; `400`; `401`; `403`; `404`; `409` (несовпадение `version`;
`details` — как в §1.4); `413` (тело > 2 МиБ); `415` (непустое тело без
`application/json`); `422` (событие, битый JSON, невалидный/чужой/удалённый
`actor_user_id`); `500`.

### 4.8 `POST /api/v1/items/{id}/undo`

Scope: `ha:write`. Тело необязательно (`OptionalApiJson<ActorRequest>`):
те же поля `actor_user_id`, `source`, правила пустого/непустого тела,
конверт ошибок `413`/`415`/`422`, отсутствие `deny_unknown_fields`, проверка
`actor_user_id` до поиска позиции и проверки окна, неизменность
`items.source`, роль `owner` и проверка scope `ha:write` после
`OptionalApiJson`, что в §4.5.

Отменяет последнее действие над позицией в течение 10 минут:

- отмена создания → мягкое удаление (`deleted_at` не `null` в ответе);
- отмена завершения/изменения → восстанавливается снимок `before` (включая
  `reminder_mode`, `reminder_offsets` и `remind_at`), `version` увеличивается.

Повторная отмена после уже применённой компенсации → `409`. Окно истекло →
`409` с `details.event_id` и `details.created_at`. Позиция менялась после
действия → `409`. Если позиция входила в массовую операцию и была откачена
этим одиночным эндпоинтом, последующий `POST /api/v1/items/bulk/{id}/undo`
(§10.2) пропустит её в `200 OK` с `skipped[].reason = "already_undone"`.

Ответ `200` — `ItemResponse` (может иметь `deleted_at != null`).

Коды: `200`; `400`; `401`; `403`; `404`; `409`; `413` (тело > 2 МиБ);
`415` (непустое тело без `application/json`); `422` (битый JSON,
невалидный/чужой/удалённый `actor_user_id`); `500`.

## 5. Snapshot

### `GET /api/v1/snapshot`

Scope: `ha:read`.

Query-параметры:

| Параметр | Тип | Обязателен | Описание |
| --- | --- | --- | --- |
| `since` | string | нет | RFC 3339. Курсор из предыдущего ответа (`next_since`). **Отсутствие параметра** означает полную синхронизацию. Пустая строка (`?since=`) — ошибка `422`: параметр нужно именно не передавать. |
| `calendar_end` | string | нет | `YYYY-MM-DD`, исключающий конец календарного горизонта. Без него `calendar_events` пуст. |

Ответ `200`:

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `server_time` | string | нет | Момент формирования ответа, RFC 3339 UTC. |
| `next_since` | string | нет | `server_time - 5 секунд`. Курсор для следующего запроса. |
| `lists` | array | нет | **Всегда полный** список неудалённых списков (включая архивные), объекты `List`. От `since` не зависит. |
| `items` | array | нет | Живые (`deleted_at IS NULL`) позиции, изменённые после `since`; при полной синхронизации — все живые позиции. Объекты `ItemResponse`. |
| `deleted_item_ids` | array[uuid] | нет | Id мягко удалённых позиций, изменённых после `since`. При полной синхронизации — всегда `[]`. |
| `calendar_events` | array | нет | Вхождения календаря, только если передан `calendar_end`; иначе `[]`. Объекты `CalendarEvent` (см. §6). |
| `calendar_truncated` | boolean | нет | `true`, если `calendar_events` усечён до 1000 вхождений. |

Пример полной синхронизации:

```json
{
  "server_time": "2026-11-03T12:00:00Z",
  "next_since": "2026-11-03T11:59:55Z",
  "lists": [
    {
      "id": "019a1b2c-5b6c-7d8e-9f00-1a2b3c4d5e6f",
      "household_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b",
      "kind": "tasks",
      "name": "Задачи",
      "is_default": true,
      "is_archived": false,
      "position": 0,
      "created_at": "2026-10-01T08:00:00Z",
      "updated_at": "2026-10-01T08:00:00Z",
      "deleted_at": null
    }
  ],
  "items": [
    {
      "id": "019a1b2c-8e9f-7a0b-9c1d-4d5e6f708192",
      "household_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b",
      "list_id": "019a1b2c-5b6c-7d8e-9f00-1a2b3c4d5e6f",
      "title": "Оплатить интернет",
      "notes": null,
      "status": "open",
      "priority": "normal",
      "due_at": null,
      "due_date": "2026-11-05",
      "end_at": null,
      "end_date": null,
      "assignee_user_id": null,
      "created_by_user_id": null,
      "source": "ha_todo",
      "capture_id": null,
      "completed_at": null,
      "completed_by_user_id": null,
      "quantity": null,
      "unit": null,
      "category_id": null,
      "reminder_mode": "default",
      "reminder_offsets": null,
      "remind_at": null,
      "position": 0,
      "version": 1,
      "recurrence": null,
      "created_at": "2026-10-20T09:00:00Z",
      "updated_at": "2026-10-20T09:00:00Z",
      "deleted_at": null,
      "tags": [],
      "subtasks": [],
      "subtask_progress": {"done": 0, "total": 0}
    }
  ],
  "deleted_item_ids": [],
  "calendar_events": [],
  "calendar_truncated": false
}
```

Пример инкрементального ответа после удаления позиции:

```json
{
  "server_time": "2026-11-03T12:01:00Z",
  "next_since": "2026-11-03T12:00:55Z",
  "lists": [],
  "items": [],
  "deleted_item_ids": ["019a1b2c-8e9f-7a0b-9c1d-4d5e6f708192"],
  "calendar_events": [],
  "calendar_truncated": false
}
```

`lists` и `items` сокращены до `[]` для краткости; в реальном ответе они
содержат полный набор списков и изменённые живые позиции.

### 5.1 Полная синхронизация

Полная синхронизация — это запрос **без** параметра `since`:

- `items` — все живые позиции household (включая позиции архивных списков);
- `deleted_item_ids` — пуст;
- `lists` — все неудалённые списки;
- календарь — только если передан `calendar_end`.

Клиент должен заменить локальное состояние: позиции, которых нет в `items`,
удалить; списки, которых нет в `lists`, удалить. Так обрабатываются удаления,
совершённые до первого запроса или вне окна курсора.

### 5.2 Инкрементальная синхронизация

Если `since` передан:

- `items` — живые позиции с `updated_at > since`;
- `deleted_item_ids` — id позиций с `deleted_at IS NOT NULL` и
  `updated_at > since`;
- `lists` — по-прежнему **полный** список, а не изменения;
- `calendar_events` — по-прежнему полный горизонт от сегодня, а не изменения.

Применение:

1. Обновить/добавить позиции из `items` по `id` (не по `version`: версия
   нужна только для записи).
2. Удалить локальные позиции из `deleted_item_ids`.
3. Синхронизировать набор списков с `lists` (см. §5.3).
4. Заменить календарь, если он запрашивался.

`next_since = server_time - 5 s` создаёт перекрытие: позиции, изменённые в
последние 5 секунд, придут повторно. Это нормально: клиент применяет
изменения идемпотентно по `id`, а `deleted_item_ids` дедуплицирует.

### 5.3 Списки и их удаление

В ответе **нет** `deleted_list_ids` и версии списка. Удаление списка
определяется по отсутствию его `id` в полном массиве `lists`. Поэтому:

- сравнивайте `lists` с локальным набором на каждом ответе, даже
  инкрементальном;
- архивный список остаётся в `lists` с `is_archived: true`; сущность `todo`
  для него нужно убрать или пометить недоступной;
- удалённый список исчезает из `lists`; его позиции приходят в
  `deleted_item_ids` (при удалении списка сервер мягко удаляет их и поднимает
  `version`);
- позиции архивных списков продолжают приходить в `items`. Клиент должен
  игнорировать позиции, чей `list_id` отсутствует в `lists` или помечен
  `is_archived: true`.

### 5.4 Календарь в снапшоте

`calendar_end` задаёт исключающий конец горизонта; начало — сегодня в timezone
household. Если `calendar_end <= сегодня`, ответ успешен, но
`calendar_events = []` (это не ошибка, в отличие от `GET /calendar`).
Если `calendar_end` дальше чем на 366 дней от сегодня — `422`.

Если вхождений больше 1000, сервер сортирует их и оставляет первые 1000,
выставляя `calendar_truncated: true`; ошибки нет, чтобы не ломать
`todo`-синхронизацию. Полный горизонт в этом случае нужно запрашивать через
`GET /calendar` (но и там лимит 1000 вхождений — см. §6).

`calendar_events` — те же объекты `CalendarEvent`, что в §6: поле `kind`
(`tasks` или `events`), `assignee_user_id` (`uuid | null`) и настоящий конец
события (`end_at`/`end_date`, для вседневного — исключающий). Развёртка общая
с `GET /calendar`, поэтому многодневное событие, начавшееся до сегодня,
попадает в снапшот со своими началом и концом.

### 5.5 Когда обязательна полная синхронизация

Сервер различает только «`since` передан» и «`since` не передан». Полная
синхронизация нужна клиенту:

- при первом запуске и после потери сохранённого курсора;
- при смене токена/интеграции;
- если сервер ответил `422` на `since` (курсор повреждён) — повторить без
  `since`;
- не реже раза в сутки (политика компонента из `design.md`): мягко удалённые
  позиции хранятся 30 дней (`RETENTION_DELETED_DAYS`, по умолчанию 30), после
  чего физически удаляются и перестают попадать в `deleted_item_ids`. Курсор
  старше retention без полной синхронизации может пропустить удаления.

Курсор (`next_since`) следует сохранять между перезапусками HA; при сомнении
передавать его не нужно.

Коды: `200`; `401`; `403`; `422` (`since` не RFC 3339, `calendar_end` не
`YYYY-MM-DD`, горизонт больше 366 дней); `500`.

## 6. Calendar

### `GET /api/v1/calendar`

Scope: `ha:read`.

Query-параметры:

| Параметр | Тип | Обязателен | Описание |
| --- | --- | --- | --- |
| `start` | string | да | `YYYY-MM-DD`, начало интервала включительно. |
| `end` | string | да | `YYYY-MM-DD`, конец интервала **исключающий**. Должен быть строго больше `start`; интервал не больше 366 дней. |
| `mine_for` | string | нет | UUID активного участника household. Оставляет только позиции с `assignee_user_id = mine_for` или `assignee_user_id = null` (личные и общие задачи и события). Фильтрация выполняется **до** развёртки повторений и проверки лимита 1000 вхождений (`MAX_CALENDAR_OCCURRENCES`). Невалидный, чужой, удалённый или несуществующий UUID → `422`. |

Ответ `200`:

```json
{"events": []}
```

Элементы массива — объекты `CalendarEvent` (см. таблицу ниже).

`CalendarEvent`:

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `item_id` | uuid | нет | Позиция. |
| `list_id` | uuid | нет | Список. |
| `kind` | string | нет | Тип списка элемента: `tasks` или `events`. |
| `occurrence_key` | string | нет | Детерминированный ключ вхождения. Для all-day: `<item_id>:<YYYY-MM-DD>`; для timed: `<item_id>:<локальное время>` или `<item_id>:<UTC>` у одиночного события. |
| `start` | string | нет | Для all-day — `YYYY-MM-DD`; для timed — RFC 3339 UTC. |
| `end` | string | нет | Для all-day — следующий день за последним днём (исключающий `YYYY-MM-DD`); для timed — RFC 3339 UTC. У задачи — `start + 1 час`; у события — настоящий конец из `end_at`, а без него — `start + 1 час`. |
| `all_day` | boolean | нет | `true` для `due_date`, `false` для `due_at`. |
| `title` | string | нет | Название позиции. |
| `status` | string | нет | `open` или `done`. |
| `assignee_user_id` | uuid | да | Исполнитель позиции; `null` для общих задач и событий без исполнителя. |

Пример запроса:

```http
GET /api/v1/calendar?start=2026-11-01&end=2027-04-01
```

Пример ответа:

```json
{
  "events": [
    {
      "item_id": "019a1b2c-8e9f-7a0b-9c1d-4d5e6f708192",
      "list_id": "019a1b2c-5b6c-7d8e-9f00-1a2b3c4d5e6f",
      "kind": "tasks",
      "occurrence_key": "019a1b2c-8e9f-7a0b-9c1d-4d5e6f708192:2026-11-10",
      "start": "2026-11-10",
      "end": "2026-11-11",
      "all_day": true,
      "title": "Вседневная",
      "status": "open",
      "assignee_user_id": null
    },
    {
      "item_id": "019a1b2c-a1b2-7c3d-8e4f-5e6f708192a3",
      "list_id": "019a1b2c-7d8e-7f90-8a1b-3c4d5e6f7081",
      "kind": "events",
      "occurrence_key": "019a1b2c-a1b2-7c3d-8e4f-5e6f708192a3:2026-11-11T11:00:00Z",
      "start": "2026-11-11T11:00:00Z",
      "end": "2026-11-11T12:30:00Z",
      "all_day": false,
      "title": "Маникюр",
      "status": "open",
      "assignee_user_id": null
    },
    {
      "item_id": "019a1b2c-b2c3-7d4e-9f5a-6f708192a3b4",
      "list_id": "019a1b2c-7d8e-7f90-8a1b-3c4d5e6f7081",
      "kind": "events",
      "occurrence_key": "019a1b2c-b2c3-7d4e-9f5a-6f708192a3b4:2027-03-05",
      "start": "2027-03-05",
      "end": "2027-03-11",
      "all_day": true,
      "title": "Отпуск",
      "status": "open",
      "assignee_user_id": null
    }
  ]
}
```

Правила:

- В выдачу попадают только позиции списков `kind=tasks` и `kind=events`,
  неудалённых и неархивных, у которых есть `due_at`, `due_date` или
  повторение. Позиции `shopping` и `checklist` в календарь не попадают.
- Завершённые задачи тоже попадают (`status: "done"`); фильтрация — на
  стороне клиента/карточки. События всегда `open`.
- У события `due_*` — начало, `end_*` — конец. Конец в ответе исключающий:
  `end_at` отдаётся как есть, а `end_date` — как день, следующий за последним
  (многодневное событие `2027-03-05`..`2027-03-10` даёт `end: "2027-03-11"`).
  Если конца нет, событие длится час (timed) или день (all-day).
- Повторяющаяся позиция разворачивается в отдельные события на интервале
  `[start, end)`; `until` учитывается. Каждое вхождение повторяющегося события
  сохраняет длительность события, включая многодневную. Развёртка событий
  начинается раньше `start` на длительность, поэтому вхождение, начавшееся до
  интервала и ещё идущее в нём, входит в ответ; лишние вхождения отбрасываются,
  дубликатов нет.
- При завершении серии следующее вхождение — первое строго позже текущего
  срока и момента завершения; пропущенные вхождения не накапливаются.
- Одиночное timed-событие относится к локальной дате household timezone;
  повторяющееся — к локальной дате `recurrence.timezone`.
- Порядок: локальная дата начала, затем all-day раньше timed, затем момент
  времени, затем `occurrence_key`.
- Больше 1000 вхождений на запрос → `422 validation_error` (в отличие от
  снапшота, где календарь усекается).

Коды: `200`; `401`; `403`; `422` (нет `start`/`end`, неверный формат,
`end <= start`, интервал > 366 дней, > 1000 вхождений, невалидный/чужой/удалённый
`mine_for`); `500`.

## 7. Capture

Все маршруты `/capture` и `/captures/*` требуют scope `capture:write`.
Если capture выключен (`CAPTURE_API_ENABLED=false`), маршруты не
регистрируются и дают `404 not_found` (включая `undo-last`), без вызова LLM и
разбора тела.

Разбор создаёт задачи, покупки, пункты чек-листа и события. Список событий
задаётся `list_id`; без него событие идёт в список событий по умолчанию.
Событие без начала в `auto` не создаётся: ответ деградирует до одной
fallback-позиции (см. §7.1).

### 7.1 `POST /api/v1/capture`

Scope: `capture:write`. `Content-Type: application/json`. Лимит тела —
16 КиБ (`413 payload_too_large`).

Заголовки:

| Заголовок | Обязателен | Описание |
| --- | --- | --- |
| `Authorization` | да | Bearer-токен. |
| `Content-Type` | да | `application/json`. |
| `Idempotency-Key` | нет | Ключ повтора. Если заданы и заголовок, и поле `idempotency_key`, значения должны совпасть, иначе `422`. |
| `X-Request-Id` | нет | Пробрасывается в ответ. |

Тело (`deny_unknown_fields` — неизвестное поле даёт `422`):

| Поле | Тип | Обязательно | Ограничения |
| --- | --- | --- | --- |
| `text` | string | да | После trim 1..`CAPTURE_MAX_TEXT_CHARS` (по умолчанию 2000). |
| `source` | string | да | `ha_voice`, `ha_automation`, `api`, `shortcut`. `telegram` запрещён. |
| `mode` | string | да | `auto` или `draft`. |
| `hint` | string | нет | `tasks`, `shopping`, `checklist` — тип списка по умолчанию для всех элементов. `events` не принимается: список событий задаётся через `list_id`. |
| `list_id` | uuid | нет | Конкретный список household; приоритетнее `hint`. Неизвестный, чужой или архивный список → `422` (`Unknown list`). Список `events` допустим: разбор создаёт события. |
| `idempotency_key` | string | нет | 1..128 видимых ASCII (`0x21..0x7E`, без пробелов). Пустая строка = без ключа. |
| `author_user_id` | uuid | нет | Активный участник household, от имени которого выполняется capture. Валидируется через `ensure_active_member` **после** резерва `Idempotency-Key` (при `422` резерв освобождается; уже завершённый replay продолжает отдавать сохранённый ответ даже после удаления участника). Включается в `request_hash` только при `Some(...)` (для обратной совместимости с `tasklerq-ha`). Пробрасывается в контекст `capture-v4` для разрешения «я/мне», в `llm_runs.user_id`, в аудит `llm_validation_failed`, в ветки `auto`/`draft` и `fallback`; подавляет уведомление о самоназначении. |

```json
{
  "text": "завтра купить молоко и хлеб",
  "source": "ha_voice",
  "mode": "auto",
  "hint": "shopping",
  "list_id": null,
  "idempotency_key": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b"
}
```

Ответ `200` (не `201`):

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `capture_id` | uuid | нет | Идентификатор capture; у черновика совпадает с `draft_id`. У `rejected` — сгенерированный id, ресурса capture с ним нет. |
| `status` | string | нет | `applied`, `draft`, `rejected`. |
| `fallback` | boolean | нет | `true`, если создана одна позиция из исходного текста без LLM. |
| `speech` | string | нет | Русская фраза для озвучивания, до 200 символов. |
| `items` | array | нет | Созданные элементы (`applied`) или элементы черновика (`draft`); у `rejected` — `[]`. |
| `items[].id` | uuid | да | Id созданной позиции; у черновика `null`. |
| `items[].title` | string | нет | Название. |
| `items[].list_id` | uuid | да | Список; у черновика может быть `null`, если список ещё не выбран. |
| `items[].kind` | string | нет | `tasks`, `shopping`, `checklist`, `events`. |
| `items[].due_date` | string | да | `YYYY-MM-DD`; у события — начало (вседневное). |
| `items[].due_at` | string | да | RFC 3339 UTC; у события — начало. |
| `items[].end_date` | string | да | `YYYY-MM-DD`, последний день вседневного события включительно; у остальных `null`. |
| `items[].end_at` | string | да | RFC 3339 UTC, конец события со временем; у остальных `null`. |
| `items[].assignee_user_id` | uuid | да | Назначенный исполнитель (`#[serde(default)]` для совместимости при replay сохранённых ответов). В режиме `draft` заполняется при валидации исполнителя, даже если другое поле элемента невалидно. |
| `draft_id` | uuid | да | Id черновика при `status=draft`; иначе `null`. |
| `expires_at` | string | да | TTL черновика (15 минут) при `status=draft`; иначе `null`. |
| `clarifications` | array[string] | нет | Вопросы модели, до 3; может быть непустым и у `applied`. |

Пример `applied`:

```json
{
  "capture_id": "019a1b2c-b2c3-7d4e-9f5a-6f708192a3b4",
  "status": "applied",
  "fallback": false,
  "speech": "Добавил 2 покупки: молоко, хлеб.",
  "items": [
    {
      "id": "019a1b2c-c3d4-7e5f-8a6b-708192a3b4c5",
      "title": "молоко",
      "list_id": "019a1b2c-6c7d-7e8f-9a0b-2b3c4d5e6f70",
      "kind": "shopping",
      "due_date": null,
      "due_at": null,
      "end_date": null,
      "end_at": null,
      "assignee_user_id": null
    },
    {
      "id": "019a1b2c-d4e5-7f6a-9b7c-8192a3b4c5d6",
      "title": "хлеб",
      "list_id": "019a1b2c-6c7d-7e8f-9a0b-2b3c4d5e6f70",
      "kind": "shopping",
      "due_date": null,
      "due_at": null,
      "end_date": null,
      "end_at": null,
      "assignee_user_id": null
    }
  ],
  "draft_id": null,
  "expires_at": null,
  "clarifications": []
}
```

Пример `draft`:

```json
{
  "capture_id": "019a1b2c-e5f6-7a7b-8c8d-92a3b4c5d6e7",
  "status": "draft",
  "fallback": false,
  "speech": "Сохранил черновик: 2 покупки.",
  "items": [
    {
      "id": null,
      "title": "молоко",
      "list_id": "019a1b2c-6c7d-7e8f-9a0b-2b3c4d5e6f70",
      "kind": "shopping",
      "due_date": null,
      "due_at": null,
      "end_date": null,
      "end_at": null,
      "assignee_user_id": null
    }
  ],
  "draft_id": "019a1b2c-e5f6-7a7b-8c8d-92a3b4c5d6e7",
  "expires_at": "2026-10-31T10:15:00Z",
  "clarifications": []
}
```

Пример `rejected` (ничего не создано; `200`, не ошибка):

```json
{
  "capture_id": "019a1b2c-f6a7-7b8c-9d9e-a3b4c5d6e7f8",
  "status": "rejected",
  "fallback": false,
  "speech": "Не смог добавить: дата уже прошла.",
  "items": [],
  "draft_id": null,
  "expires_at": null,
  "clarifications": []
}
```

Пример `applied` с событием: `list_id` указывает на список `events`
(«Школа» из §3), разбор возвращает форму `events`:

```json
{
  "text": "собрание в школе в четверг в 18:30",
  "source": "ha_voice",
  "mode": "auto",
  "list_id": "019a1b2c-7e9f-7a0b-9c1d-4d5e6f7081a2"
}
```

```json
{
  "capture_id": "019a1b2c-a7b8-7c9d-8e0f-b4c5d6e7f809",
  "status": "applied",
  "fallback": false,
  "speech": "Добавил событие: Собрание в школе.",
  "items": [
    {
      "id": "019a1b2c-b8c9-7d0e-9f1a-c5d6e7f8091a",
      "title": "Собрание в школе",
      "list_id": "019a1b2c-7e9f-7a0b-9c1d-4d5e6f7081a2",
      "kind": "events",
      "due_date": null,
      "due_at": "2026-11-12T15:30:00Z",
      "end_date": null,
      "end_at": null,
      "assignee_user_id": null
    }
  ],
  "draft_id": null,
  "expires_at": null,
  "clarifications": []
}
```

Если начало не названо, элемента события нет: в `auto` создаётся
fallback-позиция из исходного текста (см. ниже), а в `draft` событие остаётся в
черновике с уточнением даты. Конец события приходит в `end_at`/`end_date`, как
у `ItemResponse`; без конца оба поля `null`.

Режимы:

- `auto` — валидный разбор применяется сразу одной транзакцией. Любая
  жёсткая ошибка отклоняет весь capture (`status=rejected`). Неизвестный
  список заменяется списком по умолчанию, неизвестный/неоднозначный
  исполнитель снимается, пустые необязательные поля отбрасываются. Событие без
  начала — исключение: вместо `rejected` весь ответ деградирует до одной
  fallback-позиции из исходного текста, как при отказе всех слотов.
- `draft` — сохраняется черновик с TTL 15 минут; элементы не создаются.
  Черновик подтверждается/отменяется через `/captures/{id}/*`. Событие без
  начала остаётся в черновике с уточнением даты.

Созданные позиции получают `source`: `ha_voice` → `ha_voice`,
`ha_automation` → `ha_automation`, `api` и `shortcut` → `api`.

Разбор ограничен 20 элементами. Если модель вернула больше, ответ —
`status=rejected` (`200`), ничего не создаётся.

Событие создаётся в списке `events`: явный `list_id` списка событий или список
событий по умолчанию, если модель не назвала список. У `hint` нет значения
`events`: список событий задаётся через `list_id` или пустым `list` в ответе
модели.

Fallback (`fallback=true`, `status=applied`): одна позиция из исходного
текста, без срока/тегов/исполнителя. Список выбирается по `list_id`, затем
`hint` (список по умолчанию типа), затем список задач по умолчанию. Список
событий в fallback не используется: событие без начала создать нельзя,
поэтому позиция уходит в список задач или в подсказанный тип. Поле `speech`
имеет вид «Записал как есть в «<список>»: <название>» (до 200 символов) и
явно называет фактический список назначения, в том числе при перенаправлении
из списка событий (если имя списка недоступно — «Записал как есть.»). Работает
в `auto`, если включён `CAPTURE_VOICE_FALLBACK_RAW` (по умолчанию `true`);
имя настройки не ограничивает её источником `ha_voice`.

Коды:

| Код | Когда |
| --- | --- |
| `200` | `applied`, `draft` или `rejected`. |
| `401` | Нет/невалидный токен; проверяется до тела. |
| `403` | Нет `capture:write`; проверяется до тела. |
| `404` | Capture API выключен. |
| `409` | Тот же `Idempotency-Key` ещё обрабатывается (`Retry-After: 2`) или резерв перехвачен другим запросом (`Retry-After: 2`). |
| `413` | Тело > 16 КиБ. |
| `415` | Нет/неверный `Content-Type`. |
| `422` | Битый JSON, неизвестное поле, пустой/длинный `text`, неверные `source`/`mode`/`hint`, неизвестный/чужой/архивный `list_id`, чужой/удалённый/несуществующий `author_user_id`, неверный `Idempotency-Key`, разные значения `Idempotency-Key` в заголовке и поле, тот же ключ с другим телом. |
| `429` | Больше `CAPTURE_RATE_LIMIT_PER_MIN` (по умолчанию 10) запросов в минуту на токен, либо квота LLM исчерпана в `draft`. Всегда с `Retry-After`. |
| `500` | Внутренняя ошибка/БД. |
| `503` | LLM не настроена, сбой/таймаут всех слотов, открыты предохранители или исчерпана квота, когда fallback запрещён. |

Таймаут LLM: 8 секунд для `source=ha_voice` (`CAPTURE_VOICE_TIMEOUT_MS`),
20 секунд для остальных. Это общий бюджет разбора: он делится между
основным и резервным слотом, каждый слот вызывается не больше одного раза.
HTTP-таймаут клиента должен быть больше.

#### Идемпотентность

- Ключ уникален в рамках `(household, source)`.
- Ключ можно передать заголовком или полем; если заданы оба и различаются —
  `422`; если совпадают — используется это значение.
- Повтор с тем же ключом и тем же `text`/`source`/`mode`/`hint`/`list_id`
  (и тем же `author_user_id`, который включается в `request_hash` только при
  непустом значении) возвращает сохранённый первый ответ целиком и не вызывает
  LLM.
- Тот же ключ с другим телом (в том числе с другим `author_user_id` или
  `null` вместо UUID) → `422`.
- Валидация `author_user_id` и `list_id` выполняется после резерва ключа:
  завершённый replay работает даже после удаления участника или списка, а при
  первичной ошибке `422` резерв освобождается.
- Пока первый запрос обрабатывается → `409` с `Retry-After: 2`.
- Ошибка `5xx`/`503` или обрыв клиента освобождает ключ; повтор
  обрабатывается заново.
- `Idempotency-Key` учитывается только на `POST /capture`; у действий
  `/captures/*` его нет.

#### Лимит частоты и квота

- Лимит частоты — скользящее окно 60 секунд на токен,
  `CAPTURE_RATE_LIMIT_PER_MIN` (по умолчанию 10, конфиг 1..1000).
  `429 rate_limited`, `Retry-After` — секунды до освобождения окна.
- Квота LLM — `LLM_DAILY_QUOTA` (по умолчанию 200) разборов на household за
  скользящие 24 часа. Разбор, в котором вызывались оба слота, расходует одну
  единицу; fallback без вызова LLM — ни одной. При исчерпании:
  - `auto` + fallback разрешён → `200` с `fallback=true`;
  - `auto` + fallback запрещён → `503 service_unavailable`;
  - `draft` → `429 rate_limited` с `Retry-After: 3600`.
- LLM выключена/не настроена, предохранители слотов открыты, сбой или таймаут
  всех слотов:
  - `auto` + fallback разрешён → `200` с `fallback=true`;
  - иначе → `503 service_unavailable`.

### 7.2 `POST /api/v1/captures/{id}/confirm`

Scope: `capture:write`. Тела нет (переданное тело игнорируется).

Подтверждает внешний черновик: все его элементы создаются одной транзакцией.
Работает только с capture своего household и внешних источников
(`ha_voice`, `ha_automation`, `api`, `shortcut`). Чужой, несуществующий
capture и Telegram-черновик → `404`. Актор наследует `draft.user_id` в
`actor.user_id`, если участник ещё активен (если участник удалён —
`actor.user_id = null`, без `422`).

Ответ `200` — та же форма, что `POST /capture` со `status=applied`:

- `capture_id` — id подтверждённого capture;
- `status` — `applied`;
- `fallback` — из сохранённого черновика;
- `speech` — пересчитанная фраза;
- `items` — созданные позиции с непустыми `id`/`list_id`;
- `draft_id` и `expires_at` — `null`;
- `clarifications` — `[]`.

Повторный `confirm` уже применённого capture возвращает те же живые элементы
и ничего не создаёт. Если живых элементов не осталось (capture отменён через
`undo` или они удалены), ответ — `409` (`Capture was undone`).

Коды: `200`; `400`; `401`; `403`; `404`; `409` (черновик отменён, уже
применён и отменён через undo); `410` (черновик старше 15 минут);
`422` (элементы черновика стали невалидными); `500`.

### 7.3 `POST /api/v1/captures/{id}/cancel`

Scope: `capture:write`. Тела нет.

Отменяет ожидающий черновик. Повторная отмена и отмена истёкшего черновика —
успех. Подтверждённый capture отменить нельзя (для него есть `undo`).

Ответ `200`:

```json
{
  "capture_id": "019a1b2c-e5f6-7a7b-8c8d-92a3b4c5d6e7",
  "status": "cancelled",
  "speech": "Отменил черновик."
}
```

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `capture_id` | uuid | нет | Id capture. |
| `status` | string | нет | Всегда `cancelled`. |
| `speech` | string | нет | Русская фраза. |

Коды: `200`; `400`; `401`; `403`; `404`; `409` (capture уже применён);
`500`.

### 7.4 `POST /api/v1/captures/{id}/undo`

Scope: `capture:write`. Тела нет.

Мягко удаляет все живые элементы применённого capture (`auto` или
подтверждённого `draft`). Работает 10 минут после применения и только пока
элементы не менялись (`version = 1`, `status = open`). Актор наследует
`draft.user_id` в `actor.user_id`, если участник ещё активен (если участник
удалён — `actor.user_id = null`, без `422`). Повторный `undo` — `200` с
`removed = 0`, более ранние добавления не трогаются.

Ответ `200`:

```json
{
  "capture_id": "019a1b2c-b2c3-7d4e-9f5a-6f708192a3b4",
  "status": "undone",
  "removed": 2,
  "speech": "Отменил добавление: 2 элемента."
}
```

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `capture_id` | uuid | нет | Id capture. |
| `status` | string | нет | Всегда `undone`. |
| `removed` | integer | нет | Сколько позиций мягко удалено этим запросом. |
| `speech` | string | нет | Русская фраза. |

Коды: `200`; `400`; `401`; `403`; `404`; `409` (capture не применён или
отменён, окно 10 минут закрыто, элементы изменены/завершены); `500`.

### 7.5 `POST /api/v1/captures/undo-last`

Scope: `capture:write` (проверяется через `CaptureAuth` **до** чтения тела).
Лимит тела — 16 КиБ (`413 payload_too_large`). Тело необязательно
(`OptionalApiJson<UndoLastRequest>`, `#[serde(deny_unknown_fields)]`):

```json
{"author_user_id": "019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f"}
```

| Поле | Тип | Обязательно | Описание |
| --- | --- | --- | --- |
| `author_user_id` | uuid | нет | Активный участник household. Если задан — отменяется только последний применённый голосовой capture (`source=ha_voice`, `status=applied`) именно этого автора за окно 10 минут. Если `null` или тело отсутствует — последний голосовой capture всего household. Чужой, удалённый или несуществующий UUID → `422`. |

Правила тела (`OptionalApiJson`, см. §1.2 и §1.4):

- пустое или состоящее только из ASCII-пробелов тело принимается при любом
  `Content-Type` или без него как отсутствие тела;
- непустое тело без `Content-Type: application/json` (или
  `application/<tchar>+json`) → `415 unsupported_media_type` в JSON-конверте;
- битый JSON, невалидный UUID, неизвестное поле (`deny_unknown_fields`) или
  неактивный/чужой `author_user_id` → `422 validation_error` в JSON-конверте;
- тело больше 16 КиБ → `413 payload_too_large` в JSON-конверте.

Отменяет последний применённый capture household (или указанного
`author_user_id`) с `source=ha_voice` за последние 10 минут. Учитываются
только `status=applied`; ожидающие черновики и другие источники (включая
`ha_automation`, `api`, `shortcut`, Telegram) не считаются. Выбор — по
`applied_at` (для `auto` — момент применения, для `draft` — момент
подтверждения). При отмене актор наследует `draft.user_id` в `actor.user_id`,
если участник ещё активен (если участник удалён — `actor.user_id = null`,
без `422`).

Ответ `200` (даже если отменять нечего):

```json
{
  "capture_id": "019a1b2c-b2c3-7d4e-9f5a-6f708192a3b4",
  "status": "undone",
  "removed": 2,
  "speech": "Отменил добавление: 2 элемента."
}
```

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `capture_id` | uuid | да | Id отменённого capture; `null`, если за окно не нашлось голосового capture. |
| `status` | string | нет | Всегда `undone`. |
| `removed` | integer | нет | Сколько позиций мягко удалено. |
| `speech` | string | нет | Русская фраза; при отсутствии capture — «Нечего отменять…». |

Поведение:

- нет голосового capture за 10 минут → `capture_id: null`, `removed: 0`;
- последний уже отменён → тот же `capture_id`, `removed: 0`, более ранние
  capture не отменяются;
- элементы последнего capture изменены/завершены → `409`, ничего не
  удаляется.

Коды: `200`; `401`; `403`; `404` (capture API выключен); `409` (элементы
изменены/завершены); `413` (тело > 16 КиБ); `415` (непустое тело без
`application/json`); `422` (битый JSON, неизвестное поле, невалидный или
неактивный/чужой `author_user_id`); `500`.

## 8. Search

### `GET /api/v1/search`

Scope: `ha:read`.

Поиск и расширенная фильтрация позиций по всем неудалённым и неархивным спискам
household с курсорной пагинацией. Параметры строки запроса разбираются через
`RawQuery` + `url::form_urlencoded`:

- **Повторяющиеся ключи:** `tag` и `priority` можно передавать несколько раз
  (`?tag=дом&tag=срочно&priority=urgent&priority=high`).
- **Дубликаты одиночных ключей** (`q`, `status`, `list_kind`, `list_id`,
  `assignee_user_id`, `mine_for`, `unassigned`, `due`, `due_from`, `due_to`,
  `sort`, `limit`, `cursor`) отклоняются с `422 validation_error`.
- **Неизвестные query-ключи** игнорируются (обратная совместимость).

Query-параметры (все необязательны):

| Параметр | Тип | Описание |
| --- | --- | --- |
| `q` | string | Текстовый запрос (до `200` символов после `trim`, NUL-символ запрещён): ищет по `title`, `notes`, именам тегов и заголовкам подзадач без учёта регистра. Пустая или пробельная строка игнорируется. Длиннее 200 символов → `422`. |
| `status` | string | `open` (по умолчанию), `done` или `all`. Любое другое значение → `422`. |
| `list_kind` | string | Тип списка: `tasks`, `shopping`, `checklist` или `events`. Нельзя комбинировать `mine_for` с `list_kind != tasks` (`422`). |
| `list_id` | uuid | Фильтр по конкретному списку. Невалидный UUID → `422`. |
| `assignee_user_id` | uuid | Буквальный фильтр по исполнителю (`assignee_user_id = <uuid>`). Нельзя комбинировать с `mine_for` или `unassigned=true` (`422`). Невалидный UUID → `422`. |
| `mine_for` | uuid | Персональная выборка «мои задачи» активного участника: позиции с `assignee_user_id = mine_for` или `assignee_user_id = null` только в неархивных списках вида `tasks` (покупки, чек-листы и события не попадают). Нельзя комбинировать с `assignee_user_id`, `unassigned=true` и `list_kind != tasks` (`422`). Невалидный, чужой, удалённый или несуществующий UUID → `422`. При `mine_for` для расчёта `due`, `due_from`/`due_to` и `sort_due` используется личный часовой пояс участника (`users.timezone`) с fallback на `household.timezone`. |
| `unassigned` | string | `true` — только общие позиции без исполнителя (`assignee_user_id IS NULL`); `false` — без эффекта (no-op); любое другое значение → `422`. `unassigned=true` нельзя комбинировать с `assignee_user_id` или `mine_for` (`422`). |
| `priority` | string (повторяемый) | Фильтр по приоритету: `low`, `normal`, `high`, `urgent`. При повторении срабатывает логика `OR` (дубликаты игнорируются). Неизвестное значение → `422`. |
| `tag` | string (повторяемый) | Точное совпадение имени тега без учёта регистра; при повторении применяется логика `AND` (позиция должна иметь все перечисленные теги). Не более 10 тегов (проверяется до дедупликации), каждый 1..32 символа без управляющих символов. Пустые и пробельные значения `?tag=` игнорируются для обратной совместимости. |
| `due` | string | Относительный пресет срока: `overdue`, `today`, `tomorrow`, `next_7_days`, `no_due`, `has_due`. Нельзя комбинировать с `due_from` или `due_to` (`422`). |
| `due_from` | string | Включающее начало диапазона сроков: RFC 3339 (точный момент) или `YYYY-MM-DD` (локальная полночь в целевом часовом поясе). |
| `due_to` | string | Исключающий конец диапазона сроков: RFC 3339 (точный момент) или `YYYY-MM-DD` (локальная полночь следующего дня в целевом часовом поясе, т.е. указанная дата включается целиком). `due_from >= due_to` допускается и возвращает пустую выдачу (`200`). |
| `sort` | string | Режим сортировки: `default` (по умолчанию), `due_asc`, `priority_desc`, `created_desc`, `updated_desc`. |
| `limit` | integer | Размер страницы `1..50`, по умолчанию `20`. Не целое или вне диапазона → `422`. |
| `cursor` | string | Непрозрачный base64url-курсор из `next_cursor` предыдущей страницы. Невалидный или несовместимый с текущим `sort` / наличием `q` курсор → `422`. |

Семантика относительных пресетов `due` (раздельное сравнение `due_at` и `due_date` в целевом часовом поясе — личном при `mine_for`, иначе `household.timezone`; для вседневных событий «сегодня» считается в `household.timezone`):

- `overdue` — просроченные задачи (`due_at < now` или `due_date < today`);
  **всегда исключает** события (`list_kind = events`) и вседневные задачи на
  сегодня (`due_date = today`).
- `today` — весь локальный календарный день `[today_start, tomorrow_start)`
  (включая сегодняшние задачи со временем до `now` и вседневные задачи на
  `today`) и не прошедшие события, пересекающие сегодняшний день.
- `tomorrow` — завтрашний локальный день `[tomorrow_start, day_after_start)` и
  не прошедшие события, пересекающие завтрашний день.
- `next_7_days` — 7 календарных дней начиная с сегодняшнего
  `[today_start, plus_7_start)` (`due_date IN [today, today + 6]`) и не
  прошедшие события, начинающиеся до конца окна.
- `no_due` — позиции без срока (`due_at IS NULL AND due_date IS NULL`).
- `has_due` — позиции с любым сроком (`due_at IS NOT NULL OR due_date IS NOT NULL`).

Режимы сортировки `sort` (во всех режимах `rank` продолжает вычисляться и
возвращаться в `SearchItemResponse.rank`; для элементов без срока `sort_due`
равен `9999-12-31`, для `due_date` — локальная полночь в целевом часовом поясе):

| Значение `sort` | Порядок |
| --- | --- |
| `default` | При непустом `q`: `rank DESC, sort_due ASC, id ASC`; без `q`: `sort_due ASC, id ASC`. |
| `due_asc` | `sort_due ASC, priority DESC, id ASC`. |
| `priority_desc` | `priority DESC, sort_due ASC, id ASC` (`urgent` → `high` → `normal` → `low`). |
| `created_desc` | `created_at DESC, id DESC`. |
| `updated_desc` | `updated_at DESC, id DESC`. |

Ответ `200` (`SearchResponse`):

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `items` | array | нет | Массив `SearchItemResponse`: все поля `ItemResponse` (см. §4) плюс `list_name`, `list_kind`, `rank`. |
| `items[].list_name` | string | нет | Название списка позиции. |
| `items[].list_kind` | string | нет | Тип списка: `tasks`, `shopping`, `checklist`, `events`. |
| `items[].rank` | number | нет | Релевантность совпадения (`0.0` без `q`). |
| `next_cursor` | string | да | Курсор следующей страницы (`null`, если элементов меньше `limit`; при `items.len() == limit` всегда возвращается `Some`). |

Правила:

- Мягко удалённые позиции, удалённые и архивные списки в выдачу не попадают.
- `next_cursor` кодирует `sort`, `has_query` (признак наличия `q`) и якоря
  выбранной сортировки. Передача курсора от другого `sort` или от запроса с
  другим режимом `q` в `sort=default` отклоняется с `422`. Legacy-курсоры
  `v0.3.2` (`{"rank":...,"due":...,"id":...}` без `sort` и `has_query`)
  сохраняют совместимость в режиме `sort=default`.

Пример запроса:

```http
GET /api/v1/search?list_kind=tasks&priority=urgent&priority=high&tag=%D0%B4%D0%BE%D0%BC&tag=%D1%81%D1%80%D0%BE%D1%87%D0%BD%D0%BE&due=next_7_days&sort=priority_desc&limit=20
```

Пример ответа:

```json
{
  "items": [
    {
      "id": "019a1b2c-8e9f-7a0b-9c1d-4d5e6f708192",
      "household_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b",
      "list_id": "019a1b2c-5b6c-7d8e-9f00-1a2b3c4d5e6f",
      "title": "Оплатить интернет",
      "notes": null,
      "status": "open",
      "priority": "urgent",
      "due_at": null,
      "due_date": "2026-11-05",
      "end_at": null,
      "end_date": null,
      "assignee_user_id": "019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f",
      "created_by_user_id": "019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f",
      "source": "ha_voice",
      "capture_id": null,
      "completed_at": null,
      "completed_by_user_id": null,
      "quantity": null,
      "unit": null,
      "category_id": null,
      "reminder_mode": "default",
      "reminder_offsets": null,
      "remind_at": null,
      "position": 0,
      "version": 1,
      "recurrence": null,
      "created_at": "2026-10-20T09:00:00Z",
      "updated_at": "2026-10-20T09:00:00Z",
      "deleted_at": null,
      "tags": [],
      "subtasks": [],
      "subtask_progress": {"done": 0, "total": 0},
      "list_name": "Задачи",
      "list_kind": "tasks",
      "rank": 0.0
    }
  ],
  "next_cursor": null
}
```

Коды: `200`; `401`; `403`; `422` (дубликат одиночного ключа, `q` > 200 или с
NUL, > 10 тегов или невалидный тег, неверные `status`/`list_kind`/`priority`/
`unassigned`/`due`/`sort`/`limit`/`cursor`/`due_from`/`due_to`, несовместимый
курсор, невалидный UUID в `list_id`/`assignee_user_id`/`mine_for`, конфликты
`due` + `due_from`/`due_to`, `mine_for` + `assignee_user_id`, `unassigned=true`
+ `assignee_user_id`/`mine_for`, `mine_for` + `list_kind != tasks`,
чужой/удалённый/несуществующий `mine_for`); `500`.

## 9. Saved Views

Сохранённые виды хранят именованную спецификацию фильтра `FilterSpec` в одной
из двух областей видимости:

- `household` — семейный вид (`owner_user_id = null`), видимый и редактируемый
  всеми активными участниками и интеграцией;
- `personal` — личный вид участника (`owner_user_id = <uuid>`), видимый и
  редактируемый только при переданном совпадающем `?user_id=<owner_user_id>`.

Общие правила:

- Лимит: **не более 20 видов** в области `household` и **не более 20 личных
  видов** на каждого участника. Превышение лимита и дубликат `lower(name)` в
  той же области возвращают `409 conflict`.
- `scope` и `owner_user_id` **неизменяемы** после создания.
- На всех маршрутах с параметром `{id}` невалидный UUID в пути возвращает
  JSON-конверт `422 validation_error`.
- Единый опциональный query-параметр `?user_id=<uuid>` используется для
  доступа к личным видам, вычисления динамического фильтра `assignee = "mine"`
  и выбора личного часового пояса в `/items`. Неизвестные query-ключи
  игнорируются; дубликат `user_id` → `422`.
- **Строгий порядок проверок** (исключает утечку факта существования чужого
  личного вида):
  1. Проверка scope (`ha:read` / `ha:write` → `403`). Для `POST` и `PATCH`
     scope проверяется в `FromRequestParts` **до** разбора тела `ApiJson`,
     поэтому `403` всегда предшествует `422`/`415`/`413`.
  2. Синтаксис `{id}`, `user_id`, `limit`, `cursor` → `422`.
  3. Если передан `user_id` — проверка, что это активный участник household →
     `422`.
  4. Загрузка вида по `(household_id, id)` и проверка видимости `personal`
     (`scope == "personal" => user_id == owner_user_id`): при несовпадении,
     отсутствии `user_id` или чужом household — немедленный **`404`** (*до*
     проверки `mine`).
  5. Только для `GET /views/{id}/items`: если `filter.assignee == "mine"` и
     `user_id` не передан → **`422`**.
- **Мягкая деградация:** если сохранённый `filter` ссылается на позже
  архивированный/удалённый список или ушедшего участника, `GET /views/{id}` и
  `GET /views/{id}/items` работают без `500`/`422` (возвращают пустую выдачу),
  а переименование через `PATCH` без поля `filter` остаётся доступным.

### Объекты `SavedView` и `FilterSpec`

`SavedView`:

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `id` | uuid | нет | Идентификатор вида. |
| `household_id` | uuid | нет | Household. |
| `scope` | string | нет | `household` или `personal`. |
| `owner_user_id` | uuid | да | Владелец для `personal`; `null` для `household`. |
| `name` | string | нет | Название (1..64 символа после нормализации). |
| `filter` | object | нет | Спецификация `FilterSpec`. |
| `created_at` | string | нет | RFC 3339 UTC. |
| `updated_at` | string | нет | RFC 3339 UTC. |

`FilterSpec` (все поля опциональны на входе; при сериализации `None` и пустые
массивы опускаются):

| Поле | Тип | По умолчанию | Описание |
| --- | --- | --- | --- |
| `q` | string | `null` | Поисковый запрос (до 200 символов, без NUL). |
| `status` | string | `"open"` | `StatusQuery`: `"open"`, `"done"`, `"all"`. |
| `list_kind` | string | `null` | `ListKind`: `"tasks"`, `"shopping"`, `"checklist"`, `"events"`. |
| `list_id` | uuid | `null` | Конкретный список household (при записи проверяется видимость и совпадение с `list_kind`). |
| `assignee` | string \| object | `"any"` | `AssigneeFilter`: `"any"`, `"mine"`, `"unassigned"` или `{"user": "<uuid>"}`. |
| `priorities` | array[string] | `[]` | Массив `ItemPriority` (`"low"`, `"normal"`, `"high"`, `"urgent"`), дедуплицируется. |
| `tags` | array[string] | `[]` | До 10 тегов (1..32 символа, без пустых и управляющих символов; приводятся к нижнему регистру, дедуплицируются; логика `AND`). |
| `due` | string | `null` | `DuePreset`: `"overdue"`, `"today"`, `"tomorrow"`, `"next_7_days"`, `"no_due"`, `"has_due"`. Несовместим с `due_from`/`due_to`. |
| `due_from` | string | `null` | RFC 3339 UTC, включающее начало диапазона. |
| `due_to` | string | `null` | RFC 3339 UTC, исключающий конец диапазона. |
| `sort` | string | `"default"` | `SearchSort`: `"default"`, `"due_asc"`, `"priority_desc"`, `"created_desc"`, `"updated_desc"`. |

### 9.1 `GET /api/v1/views`

Scope: `ha:read`. Опциональный `?user_id=<uuid>`.

- Без `user_id`: возвращает только `household`-виды.
- С `user_id`: проверяет активного участника (`422` иначе) и возвращает
  `household`-виды + `personal`-виды этого участника.

Ответ `200` (`SavedViewsResponse`):

```json
{
  "views": [
    {
      "id": "019a1b2c-8e9f-7a0b-9c1d-4d5e6f708192",
      "household_id": "019a1b2c-3d4e-7f60-8a9b-0c1d2e3f4a5b",
      "scope": "household",
      "owner_user_id": null,
      "name": "Горящее",
      "filter": {
        "status": "open",
        "list_kind": "tasks",
        "assignee": "any",
        "priorities": ["urgent", "high"],
        "due": "next_7_days",
        "sort": "priority_desc"
      },
      "created_at": "2026-11-01T10:00:00Z",
      "updated_at": "2026-11-01T10:00:00Z"
    }
  ]
}
```

Коды: `200`; `401`; `403`; `422` (невалидный/дублирующийся/чужой/удалённый
`user_id`); `500`.

### 9.2 `POST /api/v1/views`

Scope: `ha:write` (проверяется до тела). `Content-Type: application/json`
(`ApiJson`).

Тело (`CreateSavedViewRequest`):

| Поле | Тип | Обязательно | Ограничения |
| --- | --- | --- | --- |
| `name` | string | да | 1..64 символа после нормализации; уникально в области без учёта регистра. |
| `scope` | string | да | `"household"` или `"personal"`. |
| `owner_user_id` | uuid | для `personal` | Обязательно и должно быть активным участником при `scope = "personal"`; запрещено (должно быть `null`/опущено) при `scope = "household"` (`422`). |
| `filter` | object | да | `FilterSpec`. Проверяется валидность, видимость `list_id` (неархивный, не удалённый, совпадает с `list_kind`), активность `assignee.user`, теги (без пустых). |

Пример запроса:

```json
{
  "name": "Мои срочные",
  "scope": "personal",
  "owner_user_id": "019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f",
  "filter": {
    "status": "open",
    "assignee": "mine",
    "priorities": ["urgent"],
    "due": "today",
    "sort": "due_asc"
  }
}
```

Ответ `201` — созданный `SavedView`.

Коды: `201`; `401`; `403`; `409` (дубликат `lower(name)` в области или лимит
20 видов); `413`; `415`; `422` (битый JSON, невалидный `filter`, пустой тег,
`personal` без `owner_user_id`, `household` с `owner_user_id`, неактивный
участник/список); `500`.

### 9.3 `GET /api/v1/views/{id}`

Scope: `ha:read`. Опциональный `?user_id=<uuid>`.

Ответ `200` — объект `SavedView`.

Коды: `200`; `401`; `403`; `404` (вид не найден, чужой household или чужой
`personal`-вид без совпадающего `user_id`); `422` (невалидный `{id}` или
невалидный/неактивный `user_id`); `500`.

### 9.4 `PATCH /api/v1/views/{id}`

Scope: `ha:write` (проверяется до тела). `Content-Type: application/json`
(`ApiJson`). Опциональный `?user_id=<uuid>` (обязателен для `personal`).

Тело (`UpdateSavedViewRequest`, **`#[serde(deny_unknown_fields)]`** — передача
`scope`, `owner_user_id` или любого неизвестного поля возвращает `422` в
стандартном JSON-конверте ошибок):

| Поле | Тип | Обязательно | Описание |
| --- | --- | --- | --- |
| `name` | string | нет | Новое название (1..64, уникально в области без учёта регистра). |
| `filter` | object | нет | Новая спецификация `FilterSpec`. Если поле опущено или `null`, текущий `filter` не перевалидируется (переименование вида с устаревшей ссылкой работает). |

Пример запроса (переименование без изменения `filter`):

```json
{"name": "Срочное на неделю"}
```

Ответ `200` — обновлённый `SavedView`.

Коды: `200`; `401`; `403`; `404` (нет вида или чужой `personal`); `409`
(дубликат `lower(name)` в области); `413`; `415`; `422` (неизвестное поле,
включая `scope`/`owner_user_id`, невалидный `{id}`/`user_id`/`name`/`filter`);
`500`.

### 9.5 `DELETE /api/v1/views/{id}`

Scope: `ha:write`. Тела нет. Опциональный `?user_id=<uuid>` (обязателен для
`personal`).

Ответ `204` без тела.

Коды: `204`; `401`; `403`; `404` (нет вида, уже удалён или чужой `personal`);
`422` (невалидный `{id}` или `user_id`); `500`.

### 9.6 `GET /api/v1/views/{id}/items`

Scope: `ha:read`.

Query-параметры (все необязательны; неизвестные игнорируются, дубликаты → `422`):

| Параметр | Тип | Описание |
| --- | --- | --- |
| `user_id` | uuid | Активный участник household. Обязателен для `personal`-вида (иначе `404`) и для видов с `filter.assignee = "mine"` (иначе `422` после проверки видимости). При передаче используется личный часовой пояс участника (`users.timezone`, fallback `household.timezone`). |
| `limit` | integer | Размер страницы `1..50`, по умолчанию `20`. |
| `cursor` | string | Курсор из `next_cursor` предыдущей страницы. |

Ответ `200` — `SearchResponse` (та же схема, что `GET /api/v1/search`).

Пример запроса:

```http
GET /api/v1/views/019a1b2c-8e9f-7a0b-9c1d-4d5e6f708192/items?user_id=019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f&limit=20
```

Коды: `200`; `401`; `403`; `404` (вид не найден или чужой `personal` —
проверяется до `mine`); `422` (невалидный `{id}`/`user_id`/`limit`/`cursor`,
вид с `assignee = "mine"` без `user_id`); `500`.

## 10. Массовые операции

Массовые операции позволяют применить одно действие (`reschedule`, `move_list`,
`assign`, `delete`, `complete`) к 1–100 элементам (`MAX_BULK_ITEMS = 100`) в
одной транзакции и при необходимости откатить его в течение 10 минут.

Общие правила:

- **Scope:** оба эндпоинта требуют `ha:write`. Scope проверяется в
  `FromRequestParts` (`WriteAuth`) **до** разбора тела и параметров пути —
  запрос без `ha:write` возвращает `403` даже на битый JSON или невалидный
  UUID в пути.
- **Время и атрибуция:** сервер использует `state.now()`. Необязательные поля
  `actor_user_id` и `source` резолвятся через `resolve_item_actor` /
  `integration_actor_for` (роль `owner` для интеграции; неактивный/чужой
  `actor_user_id` → `422`).
- **`user_id`:** необязательный UUID участника. Если `user_id` передан в
  **любой** из трёх целей (`item_ids`, `filter`, `view_id`), он валидируется
  через `ensure_active_member` (`422` для чужого/удалённого/несуществующего) и
  задаёт личный часовой пояс (`users.timezone`, fallback `household.timezone`)
  для относительных пресетов сроков и фильтров, а также доступ к `personal`
  видам и фильтру `assignee = "mine"`.
- **Лимит `MAX_BULK_ITEMS = 100`:**
  - для `item_ids`: `1 <= item_ids.len() <= 100` проверяется **до**
    дедупликации (после чего массив дедуплицируется и сортируется по
    возрастанию UUID);
  - для `filter` и `view_id`: выборка `items::matching_ids` берёт не более 100
    элементов; если подходит >100 элементов, возвращается `422` до начала
    изменений.
- **Режим `dry_run`:** при `dry_run = true` (по умолчанию `false`) выполняются
  все глобальные и поэлементные проверки без блокировок и без записей в БД;
  в ответе `bulk_operation_id` всегда `null`.
- **Запись `bulk_operations`:** при `dry_run = false` и `applied_count > 0`
  в той же транзакции создаётся строка `bulk_operations` и возвращается
  `bulk_operation_id`. При `applied_count == 0` строка не создаётся
  (`bulk_operation_id = null`).
- **Строгий порядок ошибок в `POST /api/v1/items/bulk`:**
  1. `403` — отсутствует `ha:write` (до разбора тела).
  2. `422` — синтаксис JSON, неизвестные поля (`#[serde(deny_unknown_fields)]`
     на корневом объекте и на `operation`), 0 или ≥2 целей из
     `item_ids`/`filter`/`view_id`, невалидная `operation` (например, в
     `reschedule` задано 0 или ≥2 непустых полей из `preset`/`due_at`/`due_date`),
     неактивный `actor_user_id` / `user_id` / `assignee_user_id`, недоступный
     или архивный `list_id` в `move_list`, пустой или `>100` массив `item_ids`.
  3. `404` — `view_id` не найден, принадлежит другому household или это чужой
     `personal`-вид без совпадающего `user_id` (проверяется **до** проверки
     `mine` → `422`, чтобы не раскрывать существование чужого личного вида).
  4. `422` — в `filter` или `view_id` используется `assignee = "mine"` без
     `user_id`, либо по фильтру/виду найдено >100 элементов.

### 10.1 `POST /api/v1/items/bulk`

Scope: `ha:write`. `Content-Type: application/json` (`ApiJson<BulkRequest>` с
`#[serde(deny_unknown_fields)]`).

Тело запроса (`BulkRequest`):

| Поле | Тип | Обязательно | Описание |
| --- | --- | --- | --- |
| `item_ids` | array[uuid] | ровно одно из 3 | Явный список 1–100 UUID элементов (проверка лимита до дедупликации). |
| `filter` | object | ровно одно из 3 | Спецификация `FilterSpec` (§9). |
| `view_id` | uuid | ровно одно из 3 | Идентификатор сохранённого вида (§9). |
| `operation` | object | да | Тегированный объект действия (`type` + параметры, `deny_unknown_fields`). |
| `user_id` | uuid | нет | Активный участник household (проверяется для всех 3 целей; задаёт личный часовой пояс, доступ к `personal`-виду и `mine`). |
| `actor_user_id` | uuid | нет | Участник, от имени которого выполняется действие. |
| `source` | string | нет | Источник действия (`ItemSource`, влияет на `actor_type`). |
| `dry_run` | boolean | нет | По умолчанию `false`. При `true` возвращает расчётный план без записи в БД. |

Варианты `operation` (`type`):

| `type` | Параметры | Правила |
| --- | --- | --- |
| `reschedule` | Ровно одно непустое поле: `preset` (`"today"` \| `"tomorrow"` \| `"next_week"` \| `"clear"`), `due_at` (RFC 3339) или `due_date` (`YYYY-MM-DD`). Явный `null` трактуется как незаданное поле. | Не-`clear` переносы сохраняют `anchor_date` серии (`KeepSeries`); для `due_at` пресеты сохраняют локальное время суток; `next_week` сдвигает от `max(current, today) + 7 дней`; у `Events` сдвигается `end_at`/`end_date`, но смена `due_at` ↔ `due_date` даёт `incompatible_due_kind`. |
| `move_list` | `list_id` (uuid) | Целевой список должен быть видимым (не удалён и не в архиве, иначе `422`). Элементы другого `ListKind` пропускаются (`wrong_kind`). |
| `assign` | `assignee_user_id` (uuid \| `null`; пропуск поля эквивалентен `null`) | При UUID проверяется активный участник (`422`). Открытые задачи/события ставят уведомления `Assignment` с `batched = true`. |
| `delete` | *(нет полей)* | Мягкое удаление. |
| `complete` | *(нет полей)* | Завершение задачи/покупки/чек-листа; события пропускаются (`unsupported_for_events`). |

Примеры запросов:

1. Перенос срока по `view_id` с `preset` в режиме `dry_run = true`:

```json
{
  "view_id": "019a1b2c-8e9f-7a0b-9c1d-4d5e6f708192",
  "user_id": "019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f",
  "operation": {
    "type": "reschedule",
    "preset": "tomorrow"
  },
  "dry_run": true
}
```

Ответ `200` при `dry_run = true` (`bulk_operation_id` всегда `null`):

```json
{
  "bulk_operation_id": null,
  "applied_count": 2,
  "applied_ids": [
    "019a1b2c-1111-7000-8000-000000000001",
    "019a1b2c-1111-7000-8000-000000000002"
  ],
  "skipped": [
    {
      "item_id": "019a1b2c-1111-7000-8000-000000000003",
      "reason": "already_done"
    }
  ]
}
```

2. Перенос срока с явными `due_at` и `due_date` по `item_ids` (`dry_run = false`):

```json
{
  "item_ids": [
    "019a1b2c-1111-7000-8000-000000000001",
    "019a1b2c-1111-7000-8000-000000000002"
  ],
  "actor_user_id": "019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f",
  "operation": {
    "type": "reschedule",
    "due_at": "2026-12-25T14:00:00+03:00"
  },
  "dry_run": false
}
```

```json
{
  "item_ids": [
    "019a1b2c-1111-7000-8000-000000000001"
  ],
  "operation": {
    "type": "reschedule",
    "due_date": "2026-12-25"
  }
}
```

Ответ `200` при `dry_run = false`:

```json
{
  "bulk_operation_id": "019a1b2c-9999-7000-8000-000000000001",
  "applied_count": 1,
  "applied_ids": [
    "019a1b2c-1111-7000-8000-000000000001"
  ],
  "skipped": [
    {
      "item_id": "019a1b2c-1111-7000-8000-000000000002",
      "reason": "incompatible_due_kind"
    }
  ]
}
```

3. Перенос в другой список (`move_list`) по `filter`:

```json
{
  "filter": {
    "status": "open",
    "list_kind": "tasks",
    "tags": ["дача"]
  },
  "user_id": "019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f",
  "operation": {
    "type": "move_list",
    "list_id": "019a1b2c-2222-7000-8000-000000000001"
  }
}
```

4. Назначение и снятие исполнителя (`assign` с UUID и с `null`):

```json
{
  "item_ids": ["019a1b2c-1111-7000-8000-000000000001"],
  "operation": {
    "type": "assign",
    "assignee_user_id": "019a1b2c-4a5b-7c6d-8e9f-0a1b2c3d4e5f"
  }
}
```

```json
{
  "item_ids": ["019a1b2c-1111-7000-8000-000000000001"],
  "operation": {
    "type": "assign",
    "assignee_user_id": null
  }
}
```

5. Завершение (`complete`) и мягкое удаление (`delete`):

```json
{
  "filter": { "status": "open", "list_kind": "tasks", "due": "today" },
  "operation": { "type": "complete" }
}
```

```json
{
  "item_ids": ["019a1b2c-1111-7000-8000-000000000001"],
  "operation": { "type": "delete" }
}
```

Коды `skipped[].reason` при применении:

| `reason` | Значение |
| --- | --- |
| `not_found` | Элемент не найден, удалён или находится в удалённом/архивном списке. |
| `forbidden` | Недостаточно прав на изменение/удаление элемента (например, `member` пытается удалить чужую задачу). |
| `wrong_kind` | В `move_list` тип списка элемента не совпадает с `ListKind` целевого списка. |
| `unsupported_for_kind` | Операция (`reschedule`, `assign`) не поддерживается для `shopping` / `checklist`. |
| `unsupported_for_events` | Операция (`complete` или `reschedule(clear)`) не поддерживается для `events`. |
| `unsupported_for_recurrence` | `reschedule(clear)` не поддерживается для повторяющихся элементов. |
| `incompatible_due_kind` | Для события передан несовместимый тип срока (`due_at` вместо `due_date` или наоборот). |
| `already_done` | Элемент уже выполнен (`complete`, `reschedule`, `assign`). |
| `unchanged` | Элемент уже находится в целевом состоянии (тот же список, исполнитель или срок). |

Коды ответа: `200`; `401`; `403` (до разбора тела); `404` (`view_id` не найден
или чужой `personal`-вид — до `mine` `422`); `413`; `415`; `422`; `500`.

### 10.2 `POST /api/v1/items/bulk/{id}/undo`

Scope: `ha:write` (проверяется до валидации UUID в пути). Невалидный UUID `{id}`
возвращает JSON-конверт `422 validation_error`. Тело необязательно
(`OptionalApiJson<ActorRequest>`: `actor_user_id`, `source`).

Откатывает массовую операцию в течение `UNDO_WINDOW_MINUTES` (10 минут) по
правилам `can_undo` (автор операции, `owner` или интеграция). Для каждого
элемента из `bulk_operations.entries` проверяется, что последнее событие
`item_events` совпадает с `entry.event_id`, и `after.version == current.version`
(с узким исключением `members::detach` для уже удалённой строки). Если прежний
исполнитель был удалён из household, задача восстанавливается с
`assignee_user_id = null`. Запись `undone_at` проставляется **только при
`undone_count > 0`** — если все элементы были пропущены (например, исходный
список временно заархивирован), в пределах 10 минут можно устранить причину и
повторить запрос.

Ответ `200` (`BulkUndoResponse`):

```json
{
  "bulk_operation_id": "019a1b2c-9999-7000-8000-000000000001",
  "undone_count": 1,
  "undone_ids": [
    "019a1b2c-1111-7000-8000-000000000001"
  ],
  "skipped": [
    {
      "item_id": "019a1b2c-1111-7000-8000-000000000002",
      "reason": "already_undone"
    },
    {
      "item_id": "019a1b2c-1111-7000-8000-000000000003",
      "reason": "modified_after"
    }
  ]
}
```

Коды `skipped[].reason` при отмене (`200 OK`):

| `reason` | Значение |
| --- | --- |
| `not_found` | Строка элемента физически отсутствует в БД. |
| `already_undone` | **Отдельный элемент** уже был откатан ранее одиночным `POST /api/v1/items/{id}/undo` (`latest.undo_of == entry.event_id`). |
| `modified_after` | Элемент изменялся после массовой операции (новое событие или изменение `version`, в т.ч. при удалении списка / автопродвижении события). |
| `list_unavailable` | Исходный список элемента удалён или заархивирован. |

**Разведение `already_undone` на уровне операции (`409`) и элемента (`200`):**

- **`409 Conflict` на уровне всей операции:** возвращается, когда вся массовая
  операция уже была отменена ранее (`undone_at IS NOT NULL`, т.е. предыдущий
  вызов откатил ≥1 элемента) либо истекло 10-минутное окно. Конверт ошибки:
  ```json
  {
    "error": {
      "code": "conflict",
      "message": "bulk operation has already been undone",
      "details": { "reason": "already_undone" }
    }
  }
  ```
  (при истечении окна — `"details": { "reason": "undo_window_expired" }`).
- **`200 OK` с `skipped[].reason = "already_undone"` на уровне элемента:**
  сама массовая операция ещё не откатывалась (`undone_at IS NULL`), но один из
  её элементов пользователь уже откатил отдельно через одиночный
  `POST /api/v1/items/{id}/undo`. Остальные нетронутые элементы при этом
  успешно откатываются.

Коды ответа: `200`; `401`; `403` (нет `ha:write` до разбора пути/тела, либо
недостаточно прав `can_undo`); `404` (операция не найдена или чужой household);
`409` (`error.code = "conflict"`, `error.details.reason` = `"already_undone"`
или `"undo_window_expired"`); `413`; `415`; `422` (невалидный UUID `{id}`,
битый JSON, невалидный `actor_user_id`); `500`.

## 11. Категории и магазины покупок (`/api/v1/shopping/*`)

Все маршруты `/api/v1/shopping/*` используют `AuthContext` + `require_read`
(для `GET`) или `WriteAuth` (для `POST`/`PATCH`/`DELETE`/`PUT`, `403` до
разбора пути и тела), `Path<String>` + `parse_uuid` (`422 validation_error` в
JSON-конверте), `ApiJson<T>` с `#[serde(deny_unknown_fields)]` и `state.now()`.
Названия категорий и магазинов — от 1 до 64 символов, уникальны в household без
учёта регистра.

### Объекты `ShoppingCategoryResponse` и `ShoppingStoreResponse`

`ShoppingCategoryResponse`:

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `id` | uuid | нет | Идентификатор отдела. |
| `name` | string | нет | Название отдела (1..64). |
| `position` | integer | нет | Порядковый номер отдела в household (`0..n-1`). |
| `created_at` | string | нет | RFC 3339 UTC. |
| `updated_at` | string | нет | RFC 3339 UTC. |

`ShoppingStoreResponse`:

| Поле | Тип | Nullable | Описание |
| --- | --- | --- | --- |
| `id` | uuid | нет | Идентификатор магазина. |
| `name` | string | нет | Название магазина (1..64). |
| `category_ids` | array[uuid] | нет | Настроенные отделы в порядке обхода магазина (`[]`, если порядок не задан). |
| `created_at` | string | нет | RFC 3339 UTC. |
| `updated_at` | string | нет | RFC 3339 UTC. |

### 11.1 `GET /api/v1/shopping/categories`

Scope: `ha:read`. Параметров нет.

Ответ `200`:

```json
{
  "categories": [
    {
      "id": "019a1b2c-1111-7000-8000-000000000001",
      "name": "Овощи и фрукты",
      "position": 0,
      "created_at": "2026-10-01T08:00:00Z",
      "updated_at": "2026-10-01T08:00:00Z"
    }
  ]
}
```

Коды: `200`; `401`; `403`; `500`.

### 11.2 `POST /api/v1/shopping/categories`

Scope: `ha:write`. `Content-Type: application/json` (`deny_unknown_fields`).

Тело: `{"name": "Зоотовары"}`.

Ответ `201` — `ShoppingCategoryResponse`.

Коды: `201`; `401`; `403` (до разбора тела); `409` (дубликат имени без учёта
регистра или достигнут лимит 50 категорий); `413`; `415`; `422` (пустое/>64
имя, битый JSON, неизвестное поле); `500`.

### 11.3 `PATCH /api/v1/shopping/categories/{id}`

Scope: `ha:write`. `Content-Type: application/json` (`deny_unknown_fields`).

Тело: `{"name": "Зоомагазин"}`.

Ответ `200` — обновлённый `ShoppingCategoryResponse`.

Коды: `200`; `401`; `403` (до разбора пути/тела); `404` (нет или чужой
household); `409` (дубликат имени); `413`; `415`; `422` (невалидный UUID `{id}`,
пустое/>64 имя, битый JSON, неизвестное поле); `500`.

### 11.4 `DELETE /api/v1/shopping/categories/{id}`

Scope: `ha:write`. Тела нет.

В одной транзакции блокирует категорию (`FOR UPDATE`), сбрасывает
`items.category_id = NULL` и продвигает `items.updated_at = now` у живых
позиций **без инкремента `version`** (чтобы инкрементальный снапшот HA увидел
сброс `category_id`, не ломая открытые редакторы), затем удаляет категорию
(связанные записи `shopping_category_memory` и `shopping_store_categories`
удаляются каскадом).

Ответ `204` без тела.

Коды: `204`; `401`; `403` (до разбора пути); `404` (нет или чужой household);
`422` (невалидный UUID `{id}`); `500`.

### 11.5 `PUT /api/v1/shopping/categories/order`

Scope: `ha:write`. `Content-Type: application/json` (`deny_unknown_fields`).

Тело: `{"category_ids": ["<uuid>", ...]}` — **точный полный** набор всех
идентификаторов категорий household без дубликатов. Выставляет
`position = 0..n-1` и обновляет `updated_at`.

Ответ `200` — `{"categories": [...]}` в новом порядке.

Коды: `200`; `401`; `403` (до разбора тела); `413`; `415`; `422` (дубликаты ID,
неполный набор, чужой/несуществующий ID, битый JSON, неизвестное поле); `500`.

### 11.6 `GET /api/v1/shopping/stores`

Scope: `ha:read`. Параметров нет.

Ответ `200`:

```json
{
  "stores": [
    {
      "id": "019a1b2c-2222-7000-8000-000000000001",
      "name": "Пятёрочка",
      "category_ids": [
        "019a1b2c-1111-7000-8000-000000000004",
        "019a1b2c-1111-7000-8000-000000000002"
      ],
      "created_at": "2026-10-01T08:00:00Z",
      "updated_at": "2026-10-01T08:05:00Z"
    }
  ]
}
```

Коды: `200`; `401`; `403`; `500`.

### 11.7 `POST /api/v1/shopping/stores`

Scope: `ha:write`. `Content-Type: application/json` (`deny_unknown_fields`).

Тело: `{"name": "Пятёрочка"}`.

Ответ `201` — `ShoppingStoreResponse` (с `category_ids: []`).

Коды: `201`; `401`; `403` (до разбора тела); `409` (дубликат имени без учёта
регистра или достигнут лимит 20 магазинов); `413`; `415`; `422` (пустое/>64
имя, битый JSON, неизвестное поле); `500`.

### 11.8 `PATCH /api/v1/shopping/stores/{id}`

Scope: `ha:write`. `Content-Type: application/json` (`deny_unknown_fields`).

Тело: `{"name": "ВкусВилл"}`.

Ответ `200` — обновлённый `ShoppingStoreResponse`.

Коды: `200`; `401`; `403` (до разбора пути/тела); `404` (нет или чужой
household); `409` (дубликат имени); `413`; `415`; `422` (невалидный UUID `{id}`,
пустое/>64 имя, битый JSON, неизвестное поле); `500`.

### 11.9 `DELETE /api/v1/shopping/stores/{id}`

Scope: `ha:write`. Тела нет.

Удаляет магазин и его индивидуальный порядок отделов
(`shopping_store_categories` каскадом). Участники, выбравшие этот магазин в
личных настройках Telegram, мягко деградируют в режим «По отделам».

Ответ `204` без тела.

Коды: `204`; `401`; `403` (до разбора пути); `404` (нет или чужой household);
`422` (невалидный UUID `{id}`); `500`.

### 11.10 `PUT /api/v1/shopping/stores/{id}/order`

Scope: `ha:write`. `Content-Type: application/json` (`deny_unknown_fields`).

Тело: `{"category_ids": ["<uuid>", ...]}`. Допускается частичный список
отделов household (ненастроенные пойдут после настроенных в порядке
`shopping_categories.position`), а пустой массив `{"category_ids": []}`
сбрасывает индивидуальный порядок магазина. Атомарно заменяет порядок и
обновляет `shopping_stores.updated_at`.

Ответ `200` — обновлённый `ShoppingStoreResponse`.

Коды: `200`; `401`; `403` (до разбора пути/тела); `404` (магазин не найден или
чужой household); `413`; `415`; `422` (невалидный UUID `{id}`, дубликаты ID,
чужой/несуществующий `category_id`, битый JSON, неизвестное поле); `500`.

## 12. Настройки уведомлений участника (`/api/v1/members/{id}/notifications`)

Оба маршрута используют `AuthContext` + `require_read` (`GET`) или `WriteAuth`
(`PATCH`, `403` **до** разбора пути и тела), `Path<String>` + `parse_uuid`
(`422 validation_error` в JSON-конверте) и `state.now()`.

### Объект `NotificationSettings`

Ответ всегда возвращается в **нормализованном** виде: `task_reminder_offsets`
заполнен эффективными смещениями (`[lead_minutes]` для legacy-профиля) и
отсортирован по убыванию; `event_reminder_offsets` отсортирован по убыванию
(`[]` означает наследование от задач).

| Поле | Тип | Дефолт | Описание |
| --- | --- | --- | --- |
| `reminders_enabled` | boolean | `true` | Мастер-выключатель всех напоминаний пользователя (включая `custom`, `remind_at` и повторы просроченных). |
| `digest_enabled` | boolean | `true` | Утренняя сводка включена. |
| `assignment_enabled` | boolean | `true` | Уведомления о назначении задачи. |
| `lead_minutes` | integer | `15` | Legacy-поле (`5..=1440` мин); при записи автоматически синхронизируется с `min(task_reminder_offsets).clamp(5, 1440)` для совместимости отката. |
| `task_reminder_offsets` | array[integer] | `[15]` | Смещения напоминаний для задач (`1..=3` уникальных значения `5..=10080` мин, по убыванию). |
| `event_reminder_offsets` | array[integer] | `[]` | Смещения напоминаний для событий (`[]` — наследовать от задач; иначе `1..=3` уникальных значения `5..=10080` мин, по убыванию). |
| `all_day_eve_enabled` | boolean | `false` | Напоминание накануне для вседневных задач и событий (`#d1`). |
| `all_day_eve_time` | string | `"20:00"` | Время напоминания накануне (`HH:MM`). |
| `reminder_min_priority` | string | `"all"` | `ReminderMinPriority`: `all`, `normal`, `high`, `urgent`. К событиям не применяется; на элементах перекрывается `custom` и `remind_at`. |
| `urgent_bypass_quiet_hours` | boolean | `false` | Срочные (`urgent`) напоминания, `snooze` и одиночные назначения (`batched = false`) обходят тихие часы. |
| `overdue_repeat_enabled` | boolean | `false` | Повторные напоминания по просроченным открытым задачам. |
| `overdue_repeat_hours` | integer | `24` | Интервал повтора просроченных задач (`4 \| 12 \| 24` ч). |
| `overdue_repeat_max` | integer | `3` | Максимальное число повторов просроченной задачи (`1..=3`). |
| `overdue_min_priority` | string | `"all"` | `ReminderMinPriority` для повторов просроченных задач. |
| `digest_time` | string | `"08:30"` | Время утренней сводки (`HH:MM`). |
| `digest_scope` | string | `"all"` | `DigestScope`: `all` (вся семья) или `mine` (только мои и общие). |
| `digest_skip_empty` | boolean | `false` | Пропускать запланированную утреннюю/вечернюю сводку при отсутствии задач и событий. |
| `digest_view_id` | uuid \| null | `null` | Сохранённый вид для утренней и ручной сводки (вечерняя не использует). |
| `evening_digest_enabled` | boolean | `false` | Вечерняя сводка на завтра. |
| `evening_digest_time` | string | `"20:00"` | Время вечерней сводки (`HH:MM`). |
| `all_day_time` | string | `"09:00"` | Время напоминания для вседневных задач/событий (`HH:MM`) и кнопки snooze «Завтра в …». |
| `quiet_hours_enabled` | boolean | `true` | Тихие часы включены. |
| `quiet_start` | string | `"22:00"` | Начало тихих часов (`HH:MM`); должно отличаться от `quiet_end`. |
| `quiet_end` | string | `"08:00"` | Конец тихих часов (`HH:MM`). |

### 12.1 `GET /api/v1/members/{id}/notifications`

Scope: `ha:read` (проверяется до разбора `{id}`).

Ответ `200` — нормализованный объект `NotificationSettings`:

```json
{
  "reminders_enabled": true,
  "digest_enabled": true,
  "assignment_enabled": true,
  "lead_minutes": 15,
  "task_reminder_offsets": [15],
  "event_reminder_offsets": [],
  "all_day_eve_enabled": false,
  "all_day_eve_time": "20:00",
  "reminder_min_priority": "all",
  "urgent_bypass_quiet_hours": false,
  "overdue_repeat_enabled": false,
  "overdue_repeat_hours": 24,
  "overdue_repeat_max": 3,
  "overdue_min_priority": "all",
  "digest_time": "08:30",
  "digest_scope": "all",
  "digest_skip_empty": false,
  "digest_view_id": null,
  "evening_digest_enabled": false,
  "evening_digest_time": "20:00",
  "all_day_time": "09:00",
  "quiet_hours_enabled": true,
  "quiet_start": "22:00",
  "quiet_end": "08:00"
}
```

Коды: `200`; `401`; `403` (до разбора пути); `404` (участник не найден, чужой
household или удалён); `422` (невалидный UUID `{id}`); `500`.

### 12.2 `PATCH /api/v1/members/{id}/notifications`

Scope: `ha:write` (`WriteAuth` проверяется **до** разбора пути и тела).
`Content-Type: application/json` (`ApiJson<UpdateMemberNotificationsRequest>` с
`#[serde(deny_unknown_fields)]` и строгим разбором enum без `#[serde(other)]`).

Тело — частичное обновление любых полей `NotificationSettings`:

- Неизвестные поля, опечатки в `reminder_min_priority`, `overdue_min_priority`
  или `digest_scope`, а также `null` в non-nullable полях → `422 validation_error`.
- **Порядок проверок:** `WriteAuth` (`403`) → `parse_uuid` (`422`) → разбор JSON
  `ApiJson` (`422`) → поиск активного участника в household (`404` на чужого,
  удалённого или несуществующего участника возвращается **до**
  бизнес-валидации полей тела!) → проверка `digest_view_id` и диапазонов (`422`).
- `digest_view_id`: `null` очищает привязку; UUID проверяется на видимость для
  данного участника (`saved_views::get_visible(..., Some(member_id))`) и
  совместимость `FilterSpec` со сводкой (не `status = done`, не
  `shopping`/`checklist`), иначе `422`.
- `task_reminder_offsets`: `[]` или `null` → `422`; допускается `1..=3`
  уникальных значения `5..=10080`.
- `event_reminder_offsets`: `[]` или `null` сбрасывают поле к наследованию от
  задач (`[]`); иначе `1..=3` уникальных значения `5..=10080`.
- Синхронизация `lead_minutes` (`5..=1440`):
  - передача только `lead_minutes` обновляет `task_reminder_offsets = [lead_minutes]`;
  - передача только `task_reminder_offsets` выставляет `lead_minutes = min(offsets).clamp(5, 1440)`;
  - одновременная передача `lead_minutes` и `task_reminder_offsets`, не
    согласующихся по правилу `min(offsets).clamp(5, 1440)`, → `422`.
- **Побочный эффект тихих часов (`jobs::release`):** обновление выполняется в
  транзакции под `delivery::recipient_lock` → `users FOR UPDATE`; при изменении
  тихих часов или включении `urgent_bypass_quiet_hours` отложенные уведомления
  немедленно выпускаются (или переносятся на новый `quiet_end`), как и при
  изменении настроек в Telegram.

Пример запроса:

```json
{
  "task_reminder_offsets": [1440, 60, 15],
  "event_reminder_offsets": [],
  "urgent_bypass_quiet_hours": true,
  "evening_digest_enabled": true,
  "evening_digest_time": "20:30"
}
```

Ответ `200` — обновлённый нормализованный `NotificationSettings`.

Коды: `200`; `401`; `403` (до разбора пути и тела); `404` (участник не найден,
чужой household или удалён — до бизнес-валидации тела); `413`; `415`; `422`
(невалидный UUID `{id}`, неизвестное поле, опечатка enum, `null` в non-nullable
поле, невалидные диапазоны/время, `quiet_start == quiet_end`,
`task_reminder_offsets: []|null`, конфликт `lead_minutes` и
`task_reminder_offsets`, невидимый или несовместимый `digest_view_id`); `500`.

## 13. Чего в API нет

Чтобы клиент не изобретал несуществующие вызовы:

| Отсутствует | Что делать клиенту |
| --- | --- |
| `If-Match`/`ETag`/`If-None-Match` | Передавать `version` в теле `PATCH`; обрабатывать `409`. |
| `Idempotency-Key` на `POST /api/v1/items/bulk` | Использовать `dry_run = true` для предпросмотра; при повторе уже выполненной операции элементы вернутся в `skipped` (`unchanged`/`already_done`). |
| `deleted_list_ids` в снапшоте | Сравнивать полный массив `lists` с локальным набором. |
| `version` у списка | Считать `PATCH /lists/{id}` last-write-wins. |
| `GET /api/v1/lists/{id}` (один список) | Брать список из `GET /lists` или `snapshot.lists`. |
| `GET /api/v1/captures/{id}` (просмотр черновика) | Использовать ответ `POST /capture` (`status=draft`) и действия `confirm`/`cancel`. |
| Пагинация `GET /lists` и `GET /lists/{id}/items` | Ответы возвращаются целиком. |
| `PUT` на списках/позициях/видах | Использовать `PATCH` (`PUT` используется только для замены порядка `/api/v1/shopping/categories/order` и `/api/v1/shopping/stores/{id}/order`). |
| Server push / webhook из Tasklerq в HA | Только polling (`snapshot`, `calendar`). |
| Отдельный заголовок версии API | Версия зашита в путь `/api/v1`. |
| `Retry-After` на успешных ответах | Только на `429` и `409` с занятым ключом. |

## 14. Минимальный сценарий клиента

1. `GET /household` — получить timezone и `household.id` для `unique_id`.
2. `GET /snapshot?calendar_end=<today+horizon>` без `since` — полная
   синхронизация; сохранить `next_since`.
3. Создать/обновить сущности `todo` по неархивным спискам и `calendar` по
   событиям.
4. Каждые 60 секунд (30–300): `GET /snapshot?since=<cursor>&calendar_end=…`;
   применить `items`, `deleted_item_ids`, заменить набор списков, обновить
   календарь; сохранить новый `next_since`.
5. Запись из HA:
   - создать: `POST /lists/{list_id}/items` с `source=ha_todo`;
   - изменить: `PATCH /items/{id}` с `version` из последнего снапшота;
   - завершить/открыть: `POST /items/{id}/complete|reopen` (можно с
     `version`);
   - удалить: `DELETE /items/{id}`;
   - при `409` — немедленный refresh и показать конфликт, не перезаписывать
     молча.
6. Голос/автоматизация: `POST /capture` с `Idempotency-Key`; для `draft` —
   `confirm`/`cancel` по `capture_id`; отмена последнего голосового —
   `POST /captures/undo-last`.
