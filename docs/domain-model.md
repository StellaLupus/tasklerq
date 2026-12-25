# Модель данных Tasklerq

## 1. Принципы

- **PostgreSQL — source of truth.** Очереди, черновики, уведомления и outbox
  живут в тех же таблицах, что и домен.
- **Один household на пользователя.** `household_id` — tenant-ключ всех
  запросов.
- **Единая таблица `items`.** Задачи, покупки, чек-листы и события имеют общий
  жизненный цикл; различия — в `lists.kind` и nullable-полях.
- **UUIDv7.** Сортировка по времени, безопасные идентификаторы в URL.
- **Мягкое удаление.** Элементы скрываются; вернуть удалённое можно только
  отменой (undo) в течение 10 минут, отдельного восстановления нет. Через
  30 дней retention удаляет данные физически; списки и household — так же.
- **Версии.** Каждое изменение элемента увеличивает `version`; `PATCH` требует
  `version`, `complete`/`reopen` принимают её опционально, устаревшая версия
  отклоняется (`409`).
- **Аудит.** Значимые изменения пишутся в `item_events`; членство и
  безопасность — в `audit_events`.

## 2. ER-диаграмма

```mermaid
erDiagram
    HOUSEHOLDS ||--o{ USERS : contains
    HOUSEHOLDS ||--o{ LISTS : owns
    LISTS ||--o{ ITEMS : contains
    ITEMS ||--o{ SUBTASKS : has
    ITEMS ||--o{ ITEM_TAGS : tagged
    TAGS ||--o{ ITEM_TAGS : used
    ITEMS ||--o{ ITEM_EVENTS : logs
    HOUSEHOLDS ||--o{ INVITES : issues
    HOUSEHOLDS ||--o{ API_TOKENS : owns
    HOUSEHOLDS ||--o{ CAPTURE_DRAFTS : creates
    HOUSEHOLDS ||--o{ CAPTURE_REQUESTS : reserves
    HOUSEHOLDS ||--o{ CAPTURE_JOBS : queues
    HOUSEHOLDS ||--o{ LLM_RUNS : records
    HOUSEHOLDS ||--o{ NOTIFICATION_BATCHES : groups
    USERS ||--o{ NOTIFICATION_DELIVERIES : receives
    NOTIFICATION_BATCHES ||--o{ NOTIFICATION_DELIVERIES : contains
    HOUSEHOLDS ||--o{ AUDIT_EVENTS : records
    HOUSEHOLDS ||--o{ SAVED_VIEWS : saves
    USERS |o--o{ SAVED_VIEWS : owns
    HOUSEHOLDS ||--o{ BULK_OPERATIONS : records
    USERS |o--o{ BULK_OPERATIONS : initiates
    HOUSEHOLDS ||--o{ SHOPPING_CATEGORIES : defines
    SHOPPING_CATEGORIES |o--o{ ITEMS : categorizes
    HOUSEHOLDS ||--o{ SHOPPING_STORES : defines
    SHOPPING_STORES ||--o{ SHOPPING_STORE_CATEGORIES : orders
    SHOPPING_CATEGORIES ||--o{ SHOPPING_STORE_CATEGORIES : ordered_in
    HOUSEHOLDS ||--o{ SHOPPING_CATEGORY_MEMORY : remembers
    SHOPPING_CATEGORIES ||--o{ SHOPPING_CATEGORY_MEMORY : mapped_to
    HOUSEHOLDS ||--o{ SETTINGS : configures
    SETTINGS {
        text scope
        uuid household_id
        text key
        jsonb value
        bytea secret
    }
    LLM_SLOT_CHECKS {
        text slot PK
        text fingerprint
        integer passed
        integer total
    }
```

## 3. Таблицы

### 3.1 `households`

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PK, UUIDv7. |
| `name` | `text` | 1..100 символов. |
| `timezone` | `text` | IANA, по умолчанию `Europe/Moscow`. |
| `created_at` | `timestamptz` | NOT NULL. |
| `updated_at` | `timestamptz` | NOT NULL. |
| `deleted_at` | `timestamptz` | NULL, soft delete. |

### 3.2 `users`

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PK. |
| `household_id` | `uuid` | FK → households, NOT NULL. |
| `telegram_user_id` | `bigint` | NOT NULL; UNIQUE среди `deleted_at IS NULL` (удалённый участник может вернуться по новому приглашению). |
| `telegram_chat_id` | `bigint` | NOT NULL; в приватном чате равен `telegram_user_id` (CLI `user add` задаёт его сам). |
| `display_name` | `text` | 1..64. |
| `username` | `text` | NULL, до 64. |
| `role` | `user_role` | `owner`/`member`. |
| `timezone` | `text` | NULL → используется timezone household. |
| `settings` | `jsonb` | `{"notifications": {...}, "shopping": {"list_modes": {...}}}`: настройки уведомлений (`NotificationSettings`, см. ниже) и личные режимы сортировки списков покупок (`default`/`category`/`store`). Отсутствующие поля принимают значения по умолчанию (для покупок — `category`). |
| `created_at`, `updated_at` | `timestamptz` | NOT NULL. |
| `deleted_at` | `timestamptz` | NULL. |

**`NotificationSettings` (`users.settings["notifications"]`):** все поля имеют
`#[serde(default)]` (повреждённый JSON или невалидные значения при чтении
сбрасываются в `Default`):

- `reminders_enabled` (`true`) — мастер-выключатель всех напоминаний;
- `digest_enabled` (`true`), `digest_time` (`"08:30"`), `digest_scope` (`all | mine`, по умолчанию `all`), `digest_skip_empty` (`false`), `digest_view_id` (`uuid | null`, по умолчанию `null`);
- `evening_digest_enabled` (`false`), `evening_digest_time` (`"20:00"`);
- `assignment_enabled` (`true`);
- `lead_minutes` (`15`, `5..=1440`) — legacy-поле; при каждой записи синхронизируется с `min(effective_task_offsets()).clamp(5, 1440)` для rollback-совместимости на `0032`/`v0.3.2` (расхождение на чтении в `validate()` допустимо);
- `task_reminder_offsets` (`[]` в legacy JSONB → эффективно `[lead_minutes]`; до `3` уникальных значений `5..=10080` мин по убыванию), `event_reminder_offsets` (`[]` — наследовать от задач; иначе до `3` уникальных значений `5..=10080` мин по убыванию);
- `all_day_time` (`"09:00"`), `all_day_eve_enabled` (`false`), `all_day_eve_time` (`"20:00"`);
- `reminder_min_priority` (`ReminderMinPriority`: `all | normal | high | urgent`, по умолчанию `all`; к событиям не применяется);
- `urgent_bypass_quiet_hours` (`false`);
- `overdue_repeat_enabled` (`false`), `overdue_repeat_hours` (`4 | 12 | 24`, по умолчанию `24`), `overdue_repeat_max` (`1..=3`, по умолчанию `3`), `overdue_min_priority` (`ReminderMinPriority`, по умолчанию `all`);
- `quiet_hours_enabled` (`true`), `quiet_start` (`"22:00"`), `quiet_end` (`"08:00"`, должно отличаться от `quiet_start`).

Один пользователь — один household. При удалении участника строка остаётся с
`deleted_at`, чтобы сохранить авторство задач; его назначения снимаются
(`assignee_user_id` очищается), и открытые задачи, которые были на нём,
становятся общими (раздел 3.4). В household не более одного активного `owner`
(частичный UNIQUE по `household_id` для `role = 'owner'`); владение передаётся
в одной транзакции. `telegram_user_id` не редактируется.

### 3.3 `lists`

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PK. |
| `household_id` | `uuid` | FK → households. |
| `kind` | `list_kind` | `tasks`/`shopping`/`checklist`/`events`. |
| `name` | `text` | 1..64. |
| `is_default` | `boolean` | Не более одного default на kind. |
| `is_archived` | `boolean` | По умолчанию false. |
| `position` | `integer` | Порядок в меню. |
| `created_at`, `updated_at` | `timestamptz` | NOT NULL. |
| `deleted_at` | `timestamptz` | NULL. |

Инварианты:

- default-список нельзя архивировать или удалять;
- имя уникально в household без учёта регистра среди неудалённых;
- не более 20 списков на household.

Новый household получает три списка по умолчанию: «Задачи» (`tasks`),
«Покупки» (`shopping`) и «Календарь» (`events`). «Календарь» — единственный
default-список событий; миграция `0017` добавляет его существующим household.

### 3.4 `items`

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PK. |
| `household_id` | `uuid` | FK → households. |
| `list_id` | `uuid` | FK → lists, тот же household. |
| `title` | `text` | 1..200. |
| `notes` | `text` | NULL, до 2000. |
| `status` | `item_status` | `open`/`done`. |
| `priority` | `item_priority` | По умолчанию `normal`. |
| `due_at` | `timestamptz` | NULL; взаимоисключающе с `due_date`. У события — начало. |
| `due_date` | `date` | NULL; all-day. У вседневного события — первый день. |
| `end_at` | `timestamptz` | NULL; только вместе с `due_at`, строго позже него. |
| `end_date` | `date` | NULL; только вместе с `due_date`, не раньше него; последний день события включительно. |
| `assignee_user_id` | `uuid` | NULL, FK → users; приложение проверяет тот же household. |
| `created_by_user_id` | `uuid` | NULL для системных источников; FK → users. |
| `source` | `item_source` | `telegram`/`ha_todo`/`ha_voice`/`ha_automation`/`api`/`import`. |
| `capture_id` | `uuid` | NULL, FK → `capture_drafts`; для внешнего capture. |
| `completed_at` | `timestamptz` | NULL. |
| `completed_by_user_id` | `uuid` | NULL. |
| `quantity` | `numeric(7,3)` | NULL или >0..9999.999. |
| `unit` | `text` | NULL или 0..16. |
| `category_id` | `uuid` | NULL; только для `lists.kind = 'shopping'`. Составной FK `(category_id, household_id) → shopping_categories(id, household_id) ON DELETE SET NULL (category_id)` (PG 15+, миграция `0032`). |
| `reminder_mode` | `text` | NULL (в домене `ItemReminderMode::Default`); `CHECK (reminder_mode IS NULL OR reminder_mode IN ('default', 'mute', 'custom'))` (миграция `0033`). |
| `reminder_offsets` | `integer[]` | NULL; не NULL только при `reminder_mode = 'custom'`, `1..=3` уникальных значения `5..=10080` мин по убыванию (миграция `0033`). |
| `remind_at` | `timestamptz` | NULL; разовое напоминание в точное время UTC для `tasks` (вкл. без срока) и `events`, запрещено при `reminder_mode = 'mute'` (миграция `0033`). |
| `position` | `integer` | Порядок в списке. |
| `version` | `integer` | ≥1, увеличивается при изменении. |
| `recurrence_freq` | `recurrence_freq` | NULL для не-повторяющихся. |
| `recurrence_interval` | `smallint` | 1..365. |
| `recurrence_byweekday` | `smallint[]` | ISO 1..7, только weekly. |
| `recurrence_until` | `date` | NULL. |
| `recurrence_timezone` | `text` | IANA. |
| `recurrence_anchor_date` | `date` | Исходная дата серии. |
| `recurrence_month_rule` | `month_rule` | Только для monthly: `anchor_day` (по умолчанию) или `last_day`. |
| `recurrence_occurrence_date` | `date` | NULL или дата правила, которую занимает перенесённое вхождение. |
| `recurrence_occurrence_time` | `time` | NULL или локальное время серии в `recurrence_timezone` при заданной дате слота; `NULL` — вседневная серия. |
| `search_vector` | `tsvector` | Генерируемая колонка. |
| `created_at`, `updated_at` | `timestamptz` | NOT NULL. |
| `deleted_at` | `timestamptz` | NULL. |

Check-ограничения:

```sql
CHECK (due_at IS NULL OR due_date IS NULL)
CHECK (end_at IS NULL OR end_date IS NULL)
CHECK (end_at IS NULL OR (due_at IS NOT NULL AND end_at > due_at))
CHECK (end_date IS NULL OR (due_date IS NOT NULL AND end_date >= due_date))
CHECK (quantity IS NULL OR (quantity > 0 AND quantity <= 9999.999))
CHECK (char_length(unit) <= 16)
CHECK (version >= 1)
CHECK (
  recurrence_freq IS NULL
  OR (recurrence_interval BETWEEN 1 AND 365
      AND recurrence_timezone IS NOT NULL
      AND recurrence_anchor_date IS NOT NULL)
)
CHECK (
  recurrence_freq IS NOT NULL
  OR (recurrence_interval IS NULL
      AND recurrence_byweekday IS NULL
      AND recurrence_until IS NULL
      AND recurrence_timezone IS NULL
      AND recurrence_anchor_date IS NULL
      AND recurrence_month_rule IS NULL
      AND recurrence_occurrence_date IS NULL
      AND recurrence_occurrence_time IS NULL)
)
CHECK (recurrence_occurrence_time IS NULL
       OR recurrence_occurrence_date IS NOT NULL)
CHECK (
  recurrence_freq IS DISTINCT FROM 'weekly'
  OR (recurrence_byweekday IS NOT NULL AND cardinality(recurrence_byweekday) > 0)
)
CHECK (recurrence_byweekday IS NULL
       OR recurrence_byweekday <@ ARRAY[1, 2, 3, 4, 5, 6, 7]::smallint[])
CHECK (recurrence_freq IS DISTINCT FROM 'monthly'
       OR recurrence_month_rule IS NOT NULL)
CHECK (recurrence_freq = 'monthly' OR recurrence_month_rule IS NULL)
CHECK (recurrence_until IS NULL
       OR (recurrence_until >= recurrence_anchor_date
           AND recurrence_until <= (recurrence_anchor_date + INTERVAL '5 years')::date))
-- 0033_flexible_reminders.sql:
CHECK (reminder_mode IS NULL OR reminder_mode IN ('default', 'mute', 'custom'))
-- items_reminder_offsets_chk:
CHECK (
  (reminder_mode IS DISTINCT FROM 'custom' AND reminder_offsets IS NULL)
  OR (reminder_mode IS NOT DISTINCT FROM 'custom'
      AND reminder_offsets IS NOT NULL
      AND cardinality(reminder_offsets) BETWEEN 1 AND 3)
)
-- items_reminder_mute_remind_at_chk:
CHECK (reminder_mode IS DISTINCT FROM 'mute' OR remind_at IS NULL)
```

`items_end_exclusive` избыточно: оба конца одновременно требовали бы `due_at`
и `due_date`, что запрещено их взаимоисключением; ограничение оставлено как
документирующее.

Дополнительно приложение проверяет, что повторение допустимо только для
`lists.kind = 'tasks'` и `lists.kind = 'events'`, `quantity`/`unit` — только
для `shopping`/`checklist`, а непустой `category_id` — строго для
`lists.kind = 'shopping'` (для `checklist`, `tasks` и `events` возвращается
`Validation` / `422`).
Для события `due_at`/`due_date` задают начало, а `end_at`/`end_date` — конец;
конец должен быть того же вида, что начало, а `end_date` хранится
включительно (последний день события). «Конец только у событий» и
обязательное начало события проверяет домен: ограничение БД не видит
`lists.kind`.

**Общая задача.** Открытая задача без исполнителя (`assignee_user_id IS NULL`)
считается общей задачей household независимо от того, кто и каким способом её
создал (бот, HTTP API, Home Assistant, голос). Общая задача входит в «мои
задачи» каждого участника; назначение исполнителя делает задачу личной
задачей исполнителя, снятие исполнителя — снова общей. Фильтр по конкретному
исполнителю общие задачи не включает.

### 3.5 `subtasks`

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PK. |
| `item_id` | `uuid` | FK → items, ON DELETE CASCADE. |
| `title` | `text` | 1..200. |
| `status` | `item_status` | `open`/`done`. |
| `position` | `integer` | Порядок. |
| `created_at`, `completed_at` | `timestamptz` | `completed_at` NULL для open. |

Не более 50 подзадач на элемент.

### 3.6 `tags` и `item_tags`

`tags`:

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PK. |
| `household_id` | `uuid` | FK → households. |
| `name` | `text` | 1..32, unique `(household_id, lower(name))`. |
| `created_at` | `timestamptz` | NOT NULL. |

`item_tags`: `(item_id, tag_id)` PK, оба FK с каскадным удалением. Не более 10
тегов на элемент.

### 3.7 `item_events`

| Поле | Тип | Назначение |
| --- | --- | --- |
| `id` | `uuid` | PK. |
| `household_id` | `uuid` | Tenant. |
| `item_id` | `uuid` | FK → items. |
| `actor_user_id` | `uuid` | NULL для системы/HA/голоса. |
| `actor_type` | `actor_type` | `user`/`system`/`home_assistant`/`voice`. |
| `event_type` | `event_type` | Тип события. |
| `payload` | `jsonb` | До/после, прежний срок, исполнитель. |
| `undo_of` | `uuid` | NULL; ссылка на отменяемое событие. |
| `created_at` | `timestamptz` | NOT NULL. |

Типы событий: `created`, `updated`, `completed`, `reopened`, `deleted`,
`assigned`, `unassigned`, `recurrence_changed`, `subtask_completed`,
`subtask_reopened`; `restored` зарезервирован в enum и в runtime не
выставляется: восстановление удалённой задачи выполняется только через undo,
которое пишет событие с `undo_of`. Тип события отмены: `deleted`, если после
отмены элемент удалён; `completed`, если после отмены он выполнен; `reopened`,
если он был выполнен, а после отмены открыт; иначе `updated`.

**Журнал выполнений** отдельной таблицы не имеет и строится из событий:
выполнение — это событие `completed`, для которого нет компенсирующего
события (`undo_of`), а также нет неотменённого события `reopened` после него
и до следующего `completed`. Отменённый через `undo_last` `reopened`
(компенсирующее событие с `undo_of = reopened.id`) выполнение не скрывает.
Правило покрывает и старые возвраты, записанные без `undo_of`. Название,
плановый срок и список берутся из снимка `payload.before` по отдельным полям,
поэтому битое поле не теряет запись; исполнитель — `actor_user_id`, факт —
`created_at`. Выполнения удалённых задач (`items.deleted_at IS NOT NULL`)
отбрасываются, а глубина журнала равна сроку хранения событий — 365 дней
(раздел 10).

### 3.8 `invites`

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PK. |
| `household_id` | `uuid` | FK. |
| `code_hash` | `text` | UNIQUE, SHA-256 кода. |
| `role` | `user_role` | `member`. |
| `created_by_user_id` | `uuid` | FK. |
| `expires_at` | `timestamptz` | NOW() + 72h. |
| `used_by_user_id` | `uuid` | NULL. |
| `used_at` | `timestamptz` | NULL. |
| `revoked_at` | `timestamptz` | NULL. |
| `created_at` | `timestamptz` | NOT NULL. |

Не более 5 активных приглашений на household и не более 5 созданий в час на
household.

### 3.9 `api_tokens`

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PK. |
| `household_id` | `uuid` | FK. |
| `name` | `text` | 1..64. |
| `token_hash` | `text` | UNIQUE, SHA-256. |
| `prefix` | `text` | Первые символы для отображения. |
| `scopes` | `text[]` | `ha:read`, `ha:write`, `capture:write`, `metrics:read`. |
| `created_by_user_id` | `uuid` | NULL для CLI. |
| `expires_at` | `timestamptz` | NULL. |
| `last_used_at` | `timestamptz` | NULL. |
| `revoked_at` | `timestamptz` | NULL. |
| `created_at` | `timestamptz` | NOT NULL. |

### 3.10 Очереди и состояние Telegram

`telegram_updates`:

| Поле | Тип | Назначение |
| --- | --- | --- |
| `update_id` | `bigint` | PK, `update_id` из Telegram. |
| `payload` | `jsonb` | Полный Update. |
| `status` | `update_status` | `pending`/`processed`/`dead`. Обработка идёт под `FOR UPDATE SKIP LOCKED`, поэтому отдельных `processing` и `failed` нет. После обработки `payload` заменяется на `{"redacted": true}`. |
| `attempts` | `integer` | По умолчанию 0. |
| `available_at` | `timestamptz` | Время следующей попытки. |
| `last_error` | `text` | Код/краткое описание. |
| `received_at`, `processed_at` | `timestamptz` | Время. |

`telegram_views`: `chat_id` PK, `message_id`, `view_key`, `state jsonb`,
`buried boolean` (якорь засыпан другим сообщением), `updated_at`.

`conversation_states`: `chat_id` PK, `telegram_user_id`, `kind`, `data jsonb`,
`expires_at`, `created_at`, `updated_at`; одна активная форма на чат, TTL
15 минут.

`callback_tokens`: `token_hash` PK, `telegram_user_id`, `household_id` (NULL
для онбординга), `scope` (`screen`/`notice`), `action`, `payload jsonb`,
`version`, `expires_at`, `consumed_at`, `created_at`; TTL не больше 24 часов.
Истёкший токен отклоняется; исключение — «🗑 Убрать» уведомлений (`scope =
notice`, действие `notice_close`): выполняется и после истечения. Retention
хранит такие строки до отсечки outbox, а не удаляет по `expires_at`.

### 3.11 Capture и LLM

`capture_drafts`:

| Поле | Тип | Назначение |
| --- | --- | --- |
| `id` | `uuid` | PK. |
| `household_id`, `user_id`, `chat_id` | | Владелец; `user_id`/`chat_id` NULL для внешнего capture. |
| `source` | `capture_source` | `telegram`/`ha_voice`/`ha_automation`/`api`/`shortcut`. |
| `mode` | `capture_mode` | `auto`/`draft`. |
| `idempotency_key` | `text` | NULL; повтор ключа в `capture_requests` уникален по `(household_id, source, idempotency_key)`. Резервируется до вызова LLM: параллельный повтор получает `409`. |
| `request_hash` | `text` | SHA-256 канонического тела запроса; тот же ключ с другим хешем — `422`. |
| `raw_text` | `text` | Исходный текст, до 2000. |
| `parsed` | `jsonb` | Разобранная структура, включая невалидные элементы до подтверждения. |
| `status` | `draft_status` | `pending`/`applied`/`cancelled`/`expired`; `rejected` зарезервирован в enum и пока не выставляется. |
| `fallback` | `boolean` | TRUE, если создано из исходного текста без LLM. |
| `prompt_version` | `text` | Например, `capture-v3`. |
| `telegram_message_id` | `bigint` | NULL. |
| `created_at`, `expires_at`, `applied_at` | `timestamptz` | `expires_at` — TTL подтверждения 15 минут; строка хранится вместе с `raw_text` 30 дней. |

`capture_requests`: `household_id`, `source`, `idempotency_key`, `request_hash`,
`capture_id`, `response jsonb` (NULL, пока запрос обрабатывается), `created_at`,
`completed_at`; UNIQUE `(household_id, source, idempotency_key)`. Завершённый
повтор возвращает сохранённый `response` без нового разбора; зависший резерв
перехватывается через 60 секунд.

`capture_jobs`: `id`, `household_id`, `user_id`, `chat_id`, `source`,
`input_kind`, `payload jsonb`, `status` (`capture_job_status`), `attempts`,
`available_at`, `locked_until`, `last_error`, `draft_id`, `created_at`,
`finished_at`. Задание захватывается арендой `locked_until`, поэтому упавший
воркер не теряет разбор; у `done` и `dead` текст `payload` заменяется на
`{"redacted": true}`.

`llm_runs`: `id`, `household_id`, `user_id`, `source`, `mode`,
`prompt_version`, `status` (`success`/`failure`), `error_code`, `latency_ms`,
`input_tokens`, `output_tokens`, `slot`, `attempt`, `created_at`. Исходный текст
и ответ модели не хранятся. `slot` — имя слота (`primary`/`fallback`),
`attempt` — номер вызова слота в разборе с единицы: каждая попытка пишется
отдельной строкой со своим статусом, кодом ошибки, длительностью и токенами
провайдера. У строк до миграции 0018 и у разборов без вызова слота оба поля
`NULL`. Суточная квота считает разборы, а не вызовы: строки с `attempt = 1` или
`attempt IS NULL`, поэтому разбор через основной и резервный слот расходует
одну единицу.

`llm_slot_checks`: `slot` (PK), `fingerprint`, `fingerprint_parts jsonb`,
`passed`, `total`, `p95_ms`, `report jsonb`, `checked_at`. Хранится последняя
проверка слота smoke-набором: одна строка на слот, отпечаток действующей
конфигурации и результат по фразам. Текста пользователя и ответов модели в
отчёте нет: только результаты сравнения по полям. Стандарт сравнения названий
входит в части отпечатка (`fingerprint_parts->>'titles'`); отдельной колонки
нет, проверка до появления режима читается как `strict`.

`llm_slot_settings`: `slot` (PK), `titles` (`strict` или `normalized`,
по умолчанию `strict`), `updated_at`. Стандарт сравнения названий для проверки
слота; строки нет — `strict`. Смена стандарта меняет отпечаток проверки, и
сохранённая проверка становится «устарел».

### 3.12 Outbox и уведомления

`outbox`: `seq`, `chat_id`, `kind` (`outbox_kind`), `payload jsonb`,
`dedupe_key`, `status` (`pending`/`sent`/`dead`/`skipped`), `attempts`,
`next_attempt_at`, `message_id`, `last_error`, `created_at`, `sent_at`,
`dead_at`. `dead_at` заполняется при переводе в `dead` и пуст у остальных
статусов. В `sent`, `skipped` и `dead` текст `payload` заменяется на
`{"redacted": true}`.

`notification_deliveries`: `id`, `household_id`, `user_id`, `item_id` (NULL
для сводки), `occurrence_key`, `origin_key`, `kind`, `status`, `scheduled_at`,
`deferred`, `outbox_seq`, `batch_id`, `batch_version`, `batch_state`,
`batch_snoozed_until`, `batched`, `dismissed_at`, `closed_at`, `closed_reason`,
`closed_by_event`, `replaces_message_id`, `digest_view_id` (NULL, `uuid`, без
FK на `saved_views` — миграция `0033`), `created_at`, `updated_at`; UNIQUE
`(user_id, item_id, occurrence_key, kind)`.
`kind` — `reminder`, `digest`, `assignment` или `snooze`; `status` —
`pending`, `sent` или `cancelled`.

**Форматы `occurrence_key` (`src/jobs/keys.rs`):**

- `<rfc3339>#m<offset>` — timed-напоминание со смещением `5..=10080` мин (legacy `0032`: `<rfc3339>`);
- `date:YYYY-MM-DD#d0` — вседневное напоминание в день срока (legacy `0032`: `date:YYYY-MM-DD`);
- `date:YYYY-MM-DD#d1` — вседневное напоминание накануне;
- `at:<rfc3339>` — разовое напоминание по `items.remind_at`;
- `<base>#overdue:<1..=3>` — повтор по просроченной задаче (`<base>` — `<rfc3339>` или `date:YYYY-MM-DD`);
- `digest:YYYY-MM-DD` — утренняя сводка; `digest:YYYY-MM-DD#evening` — вечерняя сводка на завтра; `digest:YYYY-MM-DD#manual:<unix_ms>` — ручная сводка.

Все 5 точек обработки `occurrence_key` сохраняют совместимость с legacy-ключами
`0032` (`<rfc3339>`, `date:YYYY-MM-DD`); при апгрейде `0032 → 0033` активные и
отправленные legacy-строки (`status IN ('pending', 'sent')`) дедуплицируются
без дублей.

`deferred` отмечает запись, хотя бы раз
отложенную тихими часами: перенесённая через полночь сводка или вседневное
напоминание не отменяются только из-за смены локальной даты. `snooze` —
отдельная доставка отложенного напоминания, её ключ включает время snooze.
`origin_key` — вхождение срока, из которого отложили snooze: ключ напоминания
(`due_at` в UTC или `date:YYYY-MM-DD`), `no-due` у задачи без срока; у
остальных видов пусто. Отложенное («😴») напоминание отменяется, если к моменту
доставки у получателя выключены напоминания, а также когда `snooze_origin`
текущего срока не равен `origin_key`. Повторный snooze на то же время
перепривязывает `pending`- или `cancelled`-запись к текущему вхождению: upsert
сбрасывает `deferred` и `batched`, переписывает `scheduled_at`, `outbox_seq` и
`replaces_message_id`, но не трогает `batch_id`, `batch_version` и
`batch_state`; затёртый другой непустой `replaces_message_id` удаляется сразу.
`batch_id` связывает доставку со сводным сообщением, `batch_version` хранит
версию задачи на момент выпуска, `batch_state` — итог действия над блоком
(`done`/`snoozed`/`missing`), `batched` отмечает групповой snooze.
`dismissed_at` — отметка уборки: ставится, когда сообщение удаляется кнопкой
«🗑 Убрать» или заменяется новым (доставка snooze, сводное сообщение, новая
сводка); статус остаётся `sent`; правки отправленных сообщений не должны
трогать запись с `dismissed_at` (контракт для 0018/0019).
`closed_at`, `closed_reason` и `closed_by_event` — отметка закрытия
отправленного уведомления перерисовкой (миграции `0026`, `0029`): когда
закрыто, причина (`completed` — задача выполнена, `assigned` — назначена
другому участнику, `unassigned` — исполнитель снят с задачи, для уведомлений
о назначении) и выполнение, по которому сообщение закрыто; для `assigned` и
`unassigned` выполнение пусто, у незакрытой доставки все три поля NULL.
Отметку ставит шаг синхронизации отправленных уведомлений и действие
«✓ Выполнено» в самом уведомлении; отмена выполнения и возврат уведомления
очищают её.
`closed_by_event` ссылается на `item_events` с ON DELETE SET NULL: при
удалении события ссылка обнуляется, запись доставки остаётся. Выборку шага
обслуживает частичный индекс по `updated_at` для `sent` (раздел 12).
`replaces_message_id` — сообщение, которое удалит этот snooze: сообщение, где
нажали кнопку snooze; у snooze из сводного сообщения пусто. Удаление ставится
после доставки нового напоминания, а при отмене snooze — сразу. Для сводок
`item_id` равен NULL, поэтому уникальность обеспечивается
`UNIQUE NULLS NOT DISTINCT` (PostgreSQL 15+). Составные внешние ключи
`(user_id, household_id)` и `(item_id, household_id)` не дают записать
получателя или элемент из чужого household. `outbox_seq` ссылается на
поставленное сообщение; пока строка `outbox` жива (срок завершённых строк
`outbox` считается от `sent_at`/`dead_at`, а для `skipped` — от `created_at`,
не меньше 48 часов от этого момента), связанная `sent`-доставка не удаляется.
После удаления строки `outbox` внешний ключ обнуляет `outbox_seq`, и
устаревшая `sent`-доставка удаляется в том же проходе retention (а более свежая
остаётся для аудита дедупликации). Завершённые доставки (`sent`, `cancelled`) хранятся 30 дней
(`RETENTION_OUTBOX_DAYS`), но не меньше 48 часов при любом значении, а для
`kind = 'reminder'` — не меньше 9 дней (`reminder_cutoff = outbox_cutoff.min(now - 9 дней)`);
строки `at:%` и `%#overdue:%` дополнительно защищены от удаления, пока задача
открыта и не удалена (для событий — `at:%`, пока событие не удалено и ещё не
прошло); `pending` не удаляются.

`notification_batches`: `id`, `household_id`, `user_id`, `chat_id`, `page`
(текущая страница сводного), `result_completed`, `result_changed`,
`created_at`, `updated_at`. Хранит одно выпущенное сводное сообщение; батч
удаляется retention, когда на него больше не ссылается ни одна доставка.

### 3.13 `audit_events`

`id`, `household_id` (NULL для системных), `actor_user_id`, `actor_type`
(источник: `user`/`system`/`home_assistant`/`voice`), `event_type`, `payload
jsonb`, `created_at`. Типы: `household_created`, `member_joined`,
`member_left`, `member_removed`, `role_changed`, `invite_created`,
`invite_used`, `invite_revoked`, `token_created`, `token_revoked`,
`auth_failed`, `rate_limited`, `llm_validation_failed`,
`auth_failure_threshold_exceeded`, `household_deleted`, `admin_login`,
`admin_login_failed`, `admin_setup_code_failed`, `admin_account_created`,
`admin_password_changed`, `admin_recovery_issued`, `admin_setting_changed`,
`owner_claim_issued`, `admin_telegram_link_issued`.

Раздел «Журнал» владельца показывает события членства
(`household_created`, `member_*`, `role_changed`, `invite_*`,
`household_deleted`) за 90 дней; события токенов и безопасности остаются в
аудите. Payload собирается из явных полей и не содержит кодов приглашений,
токенов и хешей; имена хранятся снимком на момент события. Участники и
household, созданные через `tasklerq admin`, попадают в журнал от имени
системного актора (`actor_type = system`).

### 3.14 `settings`

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `scope` | `text` | `installation` или `household`. |
| `household_id` | `uuid` | FK → households, ON DELETE CASCADE; NULL только при `scope = 'installation'`. |
| `key` | `text` | Непустой ключ из фиксированного перечня в коде. |
| `value` | `jsonb` | Обычное значение; NULL у секрета. |
| `secret` | `bytea` | Шифротекст секрета; NULL у обычного значения. |
| `updated_at` | `timestamptz` | NOT NULL, по умолчанию `now()`. |

Ограничения:

- ровно одно из `value`/`secret` (`num_nonnulls(value, secret) = 1`);
- `installation` всегда без `household_id`, `household` — всегда с ним;
- уникальность `(scope, coalesce(household_id, nil uuid), key)`: `UNIQUE`
  считает NULL различными, поэтому nil-uuid в индексе заменяет отсутствующий
  household. Этот же индекс — цель upsert при записи настройки.

Уровни. `installation` — настройка всей инсталляции, `household` — одного
household. Сейчас перечень содержит только installation-ключи; household-строки
появятся вместе с настройками Telegram. Уровень строки входит в AAD, поэтому
секрет нельзя перенести между уровнями или household.

Источники. Действующее значение собирает `settings::effective_llm` из трёх
слоёв: окружение → база (`settings`) → умолчание; у каждого поля известен
источник `env`, `db` или `default`. Окружение перекрывает базу и для отдельного
поля, и для слота целиком: слот считается заданным окружением, если задан его
URL или модель, и тогда все поля слота берутся из окружения. Слот из базы
настроен, только если есть и адрес, и модель; иначе он ненастроен с причиной
`not_set`, `incomplete` или `invalid`. Нерасшифрованный секрет делает
ненастроенным весь слот, а не только поле токена. Флаг `llm.enabled`: явное
значение из окружения, затем `llm.enabled` из базы, затем умолчание — включён,
только если основной слот задан окружением.

Перечень ключей (совпадает с `SETTING_KEYS` в `src/settings/mod.rs`):

| Ключ | Уровень | Вид | Форма | Источник |
| --- | --- | --- | --- | --- |
| `llm.enabled` | installation | обычный | bool | env → база → умолчание |
| `llm.primary.url` | installation | обычный | абсолютный `http(s)` URL | слот: env целиком → база |
| `llm.primary.model` | installation | обычный | непустая строка | слот: env целиком → база |
| `llm.primary.token` | installation | **секрет** | непустая строка | слот: env целиком → база |
| `llm.primary.timeout_ms` | installation | обычный | 100..600000 мс | слот: env целиком → база → умолчание |
| `llm.primary.extra_json` | installation | обычный | JSON-объект | слот: env целиком → база → `{}` |
| `llm.fallback.url` | installation | обычный | абсолютный `http(s)` URL | слот: env целиком → база |
| `llm.fallback.model` | installation | обычный | непустая строка | слот: env целиком → база |
| `llm.fallback.token` | installation | **секрет** | непустая строка | слот: env целиком → база |
| `llm.fallback.timeout_ms` | installation | обычный | 100..600000 мс | слот: env целиком → база → умолчание |
| `llm.fallback.extra_json` | installation | обычный | JSON-объект | слот: env целиком → база → `{}` |
| `llm.connect_timeout_ms` | installation | обычный | 10..60000 мс | env → база → умолчание |
| `llm.daily_quota` | installation | обычный | целое 1..100000 | env → база → умолчание |
| `wizard.llm_skipped` | installation | обычный | bool | база → умолчание |
| `wizard.household_skipped` | installation | обычный | bool | база → умолчание |
| `wizard.token_skipped` | installation | обычный | bool | база → умолчание |

Неизвестные ключи (например, записанные более новой версией) при чтении
игнорируются, чтобы откат на прежний образ не ломал запуск. Их секреты всё
равно проверяются readiness и перешифровываются при ротации: контекст берётся
из полей строки, а не из перечня.

Формат `secret`: XChaCha20-Poly1305; 1 байт версии формата (сейчас `1`),
8 байт id ключа (первые байты SHA-256 ключа), 24 байта nonce, затем шифротекст
с тегом Poly1305 (16 байт). AAD — версия и поля строки `scope`,
`household_id`, `key`; каждому полю предшествует длина `u32` big-endian,
отсутствующий `household_id` кодируется длиной 0. Поэтому шифротекст,
перенесённый в другую строку, уровень или household, не расшифровывается.
Шифрование всегда идёт текущим ключом `TASKLERQ_SECRET_KEY`; расшифровка —
текущим или прежним `TASKLERQ_SECRET_KEY_OLD` по id из шифротекста. Ключ
хранится в окружении, а не в базе.

### 3.15 `admin_accounts`, `admin_sessions`, `admin_one_time_codes`

Учётная запись администратора консоли не связана с `users`: это оператор
инсталляции, а не участник household.

`admin_accounts`:

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PRIMARY KEY. |
| `username` | `text` | NOT NULL, непустой после `btrim`. |
| `password_hash` | `text` | NOT NULL, строка PHC argon2id с параметрами. |
| `created_at` | `timestamptz` | NOT NULL, по умолчанию `now()`. |
| `password_changed_at` | `timestamptz` | NOT NULL, по умолчанию `now()`. |

Уникальный индекс по константному выражению `((true))` держит не более одной
строки. Внешних ключей нет; `password_changed_at` всегда заполнен, потому что
учётка создаётся только вместе с паролем.

`admin_sessions`:

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PRIMARY KEY. |
| `token_hash` | `text` | NOT NULL, UNIQUE, 64 строчных hex-символа (SHA-256 токена). |
| `created_at` | `timestamptz` | NOT NULL, по умолчанию `now()`. |
| `last_seen_at` | `timestamptz` | NOT NULL, по умолчанию `now()`; CHECK `last_seen_at >= created_at`. |

Сессия истекает через 7 дней без активности (от `last_seen_at`) и через 30 дней
после входа (от `created_at`); `last_seen_at` обновляется не чаще раза в минуту.
Индекс по `created_at` — для retention: строки старше 30 дней удаляются.
Открытый токен сессии в базе не хранится, только его хеш.

`admin_one_time_codes`:

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PRIMARY KEY. |
| `purpose` | `text` | NOT NULL; CHECK `setup` или `recovery`. |
| `household_id` | `uuid` | FK → households, ON DELETE CASCADE; NULL во всех текущих назначениях (CHECK). |
| `code_hash` | `text` | NOT NULL, UNIQUE, 64 строчных hex-символа. |
| `expires_at` | `timestamptz` | NULL только для `setup`; CHECK «у не-`setup` срок задан» и `expires_at > created_at`. |
| `used_at` | `timestamptz` | NULL, пока код не использован. |
| `created_at` | `timestamptz` | NOT NULL, по умолчанию `now()`. |

`setup` живёт без срока, пока учётной записи нет: его гасит выпуск следующего
кода или создание учётки. `recovery` живёт 15 минут. Использование —
`UPDATE ... WHERE code_hash = $1 AND used_at IS NULL AND (expires_at IS NULL OR
expires_at > now()) RETURNING ...` в одной транзакции с действием; повторный,
погашенный или истёкший код строку не возвращает. Выпуск нового кода гасит
прежние с той же парой `(purpose, household_id)`. Retention удаляет
использованные и истёкшие коды старше 7 дней; действующий код и неиспользованный
`setup` без срока остаются.

### 3.16 `saved_views`

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PK, UUIDv7. |
| `household_id` | `uuid` | FK → `households(id) ON DELETE CASCADE`, NOT NULL. |
| `scope` | `text` | NOT NULL, `CHECK (scope IN ('household', 'personal'))`. |
| `owner_user_id` | `uuid` | NULL для `household`, NOT NULL для `personal`. |
| `name` | `text` | NOT NULL, `CHECK (char_length(btrim(name)) BETWEEN 1 AND 64)`. |
| `filter_json` | `jsonb` | NOT NULL, сериализованный `FilterSpec`. |
| `created_at` | `timestamptz` | NOT NULL, по умолчанию `now()`. |
| `updated_at` | `timestamptz` | NOT NULL, по умолчанию `now()`. |

Ограничения и индексы (миграция `0030_saved_views.sql`):

- `CHECK`: `(scope = 'personal' AND owner_user_id IS NOT NULL) OR (scope = 'household' AND owner_user_id IS NULL)` (`saved_views_scope_owner_chk`);
- составной FK `(owner_user_id, household_id) -> users(id, household_id) ON DELETE CASCADE` (`saved_views_owner_household_fk`) гарантирует, что владелец личного вида принадлежит тому же household;
- два частичных уникальных индекса по `lower(name)`: `saved_views_household_name_uq` (`WHERE scope = 'household'`) и `saved_views_personal_name_uq` (`WHERE scope = 'personal'`), а также индекс выборки `saved_views_household_scope_idx`.

Правила жизненного цикла:

- **Лимит:** не более 20 видов в области `household` и не более 20 личных
  видов (`personal`) на участника; перед вставкой транзакция блокирует
  `households` или `users` через `FOR NO KEY UPDATE`. Превышение лимита и
  дубликат `lower(name)` возвращают `Conflict` (`409`).
- **Неизменяемость:** `scope` и `owner_user_id` после создания не меняются.
- **Выход / удаление участника (`members::detach`):** личные виды участника
  (`scope = 'personal' AND owner_user_id = $user_id`) удаляются в той же
  транзакции; семейные виды (`scope = 'household'`) сохраняются.
- **Экспорт (`admin::export`):** массив `saved_views` включается в выгрузку
  household в той же `REPEATABLE READ READ ONLY` транзакции с фильтром
  `sv.scope = 'household' OR u.deleted_at IS NULL` (исключает «сиротские»
  личные виды мягко удалённых пользователей, например после временного отката
  на `v0.3.2`).
- **Устаревшие ссылки:** при записи `filter` проверяются видимый список и
  активный участник; при чтении и переименовании без изменения `filter`
  устаревшие ссылки не вызывают ошибок.

### 3.17 `bulk_operations`

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PK, UUIDv7. |
| `household_id` | `uuid` | FK → `households(id) ON DELETE CASCADE`, NOT NULL. |
| `actor_user_id` | `uuid` | FK → `users(id) ON DELETE SET NULL`, NULL для системного/интеграционного актора или удалённого пользователя. |
| `actor_type` | `actor_type` | NOT NULL. |
| `operation` | `text` | NOT NULL, `CHECK (operation IN ('reschedule', 'move_list', 'assign', 'delete', 'complete'))`. |
| `entries` | `jsonb` | NOT NULL, массив `[{"item_id": "<uuid>", "event_id": "<uuid>"}]` применённых элементов. |
| `created_at` | `timestamptz` | NOT NULL, по умолчанию `now()`. |
| `undone_at` | `timestamptz` | NULL; заполняется только после успешного отката с `undone_count > 0`. |

Ограничения, индексы и жизненный цикл (миграция `0031_bulk_operations.sql`):

- **Индексы:** `bulk_operations_household_created_idx (household_id, created_at DESC)` и
  `bulk_operations_created_at_idx (created_at)` (для очистки retention).
- **Создание:** строка вставляется в той же транзакции, что и применение
  массовой операции, **только** при `!dry_run && !entries.is_empty()`.
- **Отмена (`bulk::undo`):** окно `UNDO_WINDOW_MINUTES` (10 минут); `undone_at`
  проставляется **только при `undone_count > 0`** (если все элементы были
  пропущены, например из-за временно архивного списка, повторный откат в
  пределах 10 минут допустим).
- **Экспорт (`admin::export`):** `bulk_operations` **не включается** в
  пользовательский экспорт household.
- **Retention:** физически очищается фоновой задачей `retention` по порогу
  `drafts_cutoff` (`RETENTION_DRAFTS_DAYS`, счётчик `purged_bulk_operations`).

### 3.18 `shopping_categories`, `shopping_stores`, `shopping_store_categories`, `shopping_category_memory`

Миграция `0032_shopping_categories.sql` (строго аддитивна, требует
PostgreSQL 15+ для `ON DELETE SET NULL (category_id)` и использует
`gen_random_uuid()` в бэкфиле).

`shopping_categories`:

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PK, UUIDv7 (в SQL-бэкфиле `0032` — `gen_random_uuid()`). |
| `household_id` | `uuid` | FK → `households(id) ON DELETE CASCADE`, NOT NULL. |
| `name` | `text` | NOT NULL, `CHECK (char_length(btrim(name)) BETWEEN 1 AND 64)`. |
| `position` | `integer` | NOT NULL, порядок отделов household. |
| `created_at`, `updated_at` | `timestamptz` | NOT NULL, по умолчанию `now()`. |

- Уникальный составной ключ `(id, household_id)` (`shopping_categories_id_household_uq`) для межтабличных FK внутри household и уникальный индекс `shopping_categories_household_name_uq (household_id, lower(name))`.
- **Лимит:** не более `MAX_SHOPPING_CATEGORIES = 50` отделов на household (проверяется под `FOR NO KEY UPDATE` на `households`).
- **11 стартовых редактируемых отделов (без `builtin_key`):** при создании household (`households::insert_household`), в `seed.rs` и при бэкфиле активных household в миграции `0032` создаются 11 обычных русских отделов (`position = 0..10`): «Овощи и фрукты», «Молочное и яйца», «Мясо и рыба», «Хлеб и выпечка», «Бакалея и крупы», «Заморозка», «Напитки», «Сладости и снеки», «Бытовая химия и дом», «Гигиена и уход», «Аптека». Любой отдел можно переименовать, переставить или удалить.
- **Удаление категории и HA-снапшот:** перед `DELETE` транзакция блокирует строку категории `FOR UPDATE`, сбрасывает `items.category_id = NULL` и обновляет `items.updated_at = $now` у живых позиций **без инкремента `version`** (чтобы инкрементальный снапшот HA увидел изменение, не ломая открытые редакторы), затем удаляет категорию. Для мягко удалённых позиций и каскадного удаления household страхует составной FK `items_category_household_fk` с `ON DELETE SET NULL (category_id)`.

`shopping_stores`:

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `id` | `uuid` | PK, UUIDv7. |
| `household_id` | `uuid` | FK → `households(id) ON DELETE CASCADE`, NOT NULL. |
| `name` | `text` | NOT NULL, `CHECK (char_length(btrim(name)) BETWEEN 1 AND 64)`. |
| `created_at`, `updated_at` | `timestamptz` | NOT NULL, по умолчанию `now()`. |

- Уникальный составной ключ `(id, household_id)` и уникальный индекс `shopping_stores_household_name_uq (household_id, lower(name))`.
- **Лимит:** не более `MAX_SHOPPING_STORES = 20` магазинов на household (под `FOR NO KEY UPDATE` на `households`).

`shopping_store_categories`:

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `store_id` | `uuid` | PK часть 1; составной FK `(store_id, household_id) → shopping_stores(id, household_id) ON DELETE CASCADE`. |
| `category_id` | `uuid` | PK часть 2; составной FK `(category_id, household_id) → shopping_categories(id, household_id) ON DELETE CASCADE`. |
| `household_id` | `uuid` | NOT NULL, tenant-связка для составных FK. |
| `position` | `integer` | NOT NULL, порядок отдела в магазине. |

- Задаёт индивидуальный порядок обхода отделов в магазине. Отделы, отсутствующие в `shopping_store_categories`, идут после настроенных в порядке `shopping_categories.position`; «Без категории» — в конце открытых; «Куплено» — плоским списком внизу.

`shopping_category_memory`:

| Поле | Тип | Ограничения |
| --- | --- | --- |
| `household_id` | `uuid` | PK часть 1; FK → `households(id) ON DELETE CASCADE`. |
| `normalized_title` | `text` | PK часть 2; `CHECK (char_length(btrim(normalized_title)) BETWEEN 1 AND 200)`. |
| `category_id` | `uuid` | NOT NULL; составной FK `(category_id, household_id) → shopping_categories(id, household_id) ON DELETE CASCADE`. |
| `updated_at` | `timestamptz` | NOT NULL, по умолчанию `now()`. |

- **Нормализация (`normalize_shopping_title`):** `trim`, `ё`/`Ё` → `е`, `to_lowercase`, снятие краевой пунктуации и схлопывание пробелов; пустой результат (например, `"..."`) или строка длиннее `MAX_TITLE = 200` символов (в т.ч. при расширении Unicode) возвращает `None` — операции памяти пропускаются как no-op.
- **Лимит и вытеснение:** не более `MAX_CATEGORY_MEMORY = 2000` записей на household; при превышении удаляются самые старые по `(updated_at ASC, normalized_title ASC)`.
- **Личные настройки (`users.settings["shopping"]`):** `{ "list_modes": { "<list_id>": { "mode": "default" | "category" | "store", "store_id"?: "<uuid>" } } }` (дефолт — `category`; удалённый `store_id` мягко деградирует в `category`).
- **Экспорт (`admin::export`):** массивы `shopping_categories`, `shopping_stores` (включая `category_ids` порядка отделов) и `shopping_category_memory` читаются и включаются в выгрузку household в той же `REPEATABLE READ READ ONLY` транзакции; у `items[]` присутствует `category_id`.

## 4. Перечисления

| Тип | Значения |
| --- | --- |
| `user_role` | `owner`, `member` |
| `list_kind` | `tasks`, `shopping`, `checklist`, `events` |
| `item_status` | `open`, `done` |
| `item_priority` | `low`, `normal`, `high`, `urgent` |
| `recurrence_freq` | `daily`, `weekly`, `monthly`, `yearly` |
| `month_rule` | `anchor_day`, `last_day` |
| `actor_type` | `user`, `system`, `home_assistant`, `voice` |
| `event_type` | `created`, `updated`, `completed`, `reopened`, `deleted`, `assigned`, `unassigned`, `recurrence_changed`, `subtask_completed`, `subtask_reopened`; `restored` зарезервирован |
| `update_status` | `pending`, `processed`, `dead` |
| `draft_status` | `pending`, `applied`, `cancelled`, `expired`; `rejected` зарезервирован |
| `capture_source` | `telegram`, `ha_voice`, `ha_automation`, `api`, `shortcut` |
| `capture_mode` | `auto`, `draft` |
| `item_source` | `telegram`, `ha_todo`, `ha_voice`, `ha_automation`, `api`, `import` |
| `outbox_status` | `pending`, `sent`, `dead`, `skipped` |
| `outbox_kind` | `screen`, `message`, `edit`, `delete` |
| `notification_kind` | `reminder`, `digest`, `assignment`, `snooze` |
| `notification_status` | `pending`, `sent`, `cancelled` |
| `capture_job_status` | `pending`, `running`, `done`, `dead` |
| `audit_event_type` | `household_created`, `member_joined`, `member_left`, `member_removed`, `role_changed`, `invite_created`, `invite_used`, `invite_revoked`, `token_created`, `token_revoked`, `auth_failed`, `rate_limited`, `llm_validation_failed`, `auth_failure_threshold_exceeded`, `household_deleted`, `admin_login`, `admin_login_failed`, `admin_setup_code_failed`, `admin_account_created`, `admin_password_changed`, `admin_recovery_issued`, `admin_setting_changed`, `owner_claim_issued`, `admin_telegram_link_issued` |

## 5. Инварианты

1. Элемент и его список принадлежат одному household.
2. `due_at` и `due_date` не могут быть заполнены одновременно; `end_at` и
   `end_date` тоже взаимоисключающие и допустимы только при соответствующем
   виде начала.
3. Повторение допустимо только для `tasks`; `weekly` требует непустой
   `byweekday`; `interval` 1..365; `until` не раньше якоря и не позже +5 лет.
4. `quantity` >0..9999.999; `unit` до 16 символов.
5. `title` 1..200; `notes` до 2000; тегов ≤10; подзадач ≤50.
6. Исполнитель — участник того же household; автор-пользователь, если указан,
   тоже участник. Для системного источника `created_by_user_id` может быть NULL.
7. В household ровно один default-список каждого из `tasks`, `shopping` и
   `events`; их нельзя удалить/архивировать.
8. `done` требует `completed_at`; `completed_by_user_id` заполняется, если
   действие совершил пользователь, и остаётся NULL у системных источников.
9. `version` монотонно растёт; конфликт версий не применяется.
10. Удалённые элементы не видны в API, поиске, календаре и HA.
11. Пользователь состоит не более чем в одном household.
12. Тег уникален в household без учёта регистра.
13. Приглашение одноразовое; код хранится только как хеш.
14. API-токен хранится только как хеш; scopes обязательны.
15. Ключ уведомления уникален; повтор не создаёт дубль.
16. Ключ `idempotency_key` внешнего capture уникален в рамках
    `(household_id, source)`; повтор возвращает исходный результат.
17. Все элементы одного capture создаются и отменяются вместе; частичного
    применения нет.
18. `source` элемента неизменяем; `capture_id` очищается при retention, элемент
    остаётся.
19. `capture_drafts.source=shortcut` создаёт элементы с `items.source=api`;
    `ha_voice` и `ha_automation` сохраняются как есть.
20. В области `household` не более 20 сохранённых видов, и у каждого участника
    не более 20 личных видов (`personal`); имя уникально без учёта регистра в
    пределах области; `scope` и `owner_user_id` неизменяемы.
21. При удалении или выходе участника (`members::detach`) его личные
    `saved_views` удаляются в той же транзакции, семейные сохраняются;
    `admin::export` включает `saved_views` с исключением личных видов мягко
    удалённых пользователей.
22. В household не более 50 категорий покупок (`shopping_categories`), не более
    20 магазинов (`shopping_stores`) и не более 2000 записей памяти
    автокатегоризации (`shopping_category_memory`, с вытеснением самых старых);
    имена категорий и магазинов уникальны в household без учёта регистра;
    `items.category_id` допустим только для `lists.kind = 'shopping'` и связан
    составным FK в пределах household.

## 6. Состояния

### Элемент

```text
           complete                 reopen
  open ───────────────▶ done ───────────────▶ open
    │                     │
    │ delete              │ delete
    ▼                     ▼
 deleted ◀────────────── deleted
    │ undo (10 мин)       │ undo (10 мин)
    └────────▶ open       └────────▶ done
```

Мягкое удаление сохраняет прежний статус; отмена удаления возвращает его.
Отдельного восстановления нет: удаление отменяется только через undo в
течение 10 минут, после 30 дней retention удаляет запись физически.
Событие отмены ссылается на отменяемое через `undo_of`; его тип определяется
результатом: `deleted`, если после отмены элемент удалён; `completed`, если
после отмены он выполнен; `reopened`, если он был выполнен, а после отмены
открыт; иначе `updated`.
Повторяющаяся задача после завершения остаётся `open` с новым сроком, если
следующее вхождение существует; иначе становится `done`.

**Возврат выполнения.** `revert_completion(item_id, completion_id)` возвращает
только последнее неотменённое выполнение элемента. У задачи без повторения
возврат действует как `reopen`, но пишет `undo_of`. У повторяющейся задачи
возврат допустим, только пока `items.version` равна версии из `payload.after`
выполнения, то есть задачу не меняли после него; иначе операция возвращает
конфликт и ничего не меняет.
Возврат ставит элемент в `open`, восстанавливает из `payload.before`
`due_at`/`due_date`, слот вхождения
(`recurrence_occurrence_date`/`recurrence_occurrence_time`) и
`completed_at`/`completed_by_user_id`, увеличивает `version` и пишет
`reopened` с `undo_of = completion_id`. Поэтому выполнение перестаёт попадать
в журнал по правилу неотменённого выполнения.

### Черновик

```text
pending ──confirm──▶ applied
   │
   ├──cancel──▶ cancelled
   └──ttl─────▶ expired
```

`applied`, `cancelled`, `expired` — терминальные. Значение `rejected` в enum
`draft_status` зарезервировано и пока нигде не выставляется: отказ разбора
(`status=rejected` в ответе capture) не создаёт черновик.

### Очередь обновлений

```text
pending ──ok──▶ processed
   │
   ├──retry (attempts+1, available_at)──▶ pending
   └──max attempts──▶ dead
```

### Outbox

```text
pending ──ok──▶ sent
   │
   ├──retry (attempts+1, next_attempt_at)──▶ pending
   ├──удалено/недоступно──▶ skipped
   └──max attempts──▶ dead
```

### Приглашение

```text
active ──use──▶ used
   ├──revoke──▶ revoked
   └──ttl─────▶ expired
```

## 7. Повторения

### Правило

```text
freq:      daily | weekly | monthly | yearly
interval:  1..365
weekdays:  ISO 1..7, только weekly
month_rule: anchor_day | last_day, только monthly
until:     date | null
timezone:  IANA
anchor:    date — исходная дата серии
slot:      date | null — дата правила, которую занимает перенесённое вхождение
slot_time: time | null — время суток серии при заданной дате слота
```

Текущий срок (`due_at`/`due_date`) — ближайшее вхождение. Следующее вхождение
вычисляется от якоря, а не от текущего срока. Если срок при создании не указан
(например, LLM вернула только правило), якорем и первым сроком становится
ближайшее по правилу вхождение не раньше сегодняшнего дня.

**Слот вхождения.** При переносе текущего вхождения в `recurrence_occurrence_date`
записывается дата правила, которую оно занимало (`coalesce(прежний слот, дата
текущего срока)`), а в `recurrence_occurrence_time` — время суток серии
(локальное время текущего срока или `NULL` для вседневного). Повторный перенос
слот не меняет; возврат срока на исходные дату и время суток обнуляет оба поля.
Выполнение, смена срока или правила поля обнуляют. `NULL` в дате означает, что
срок стоит на своей дате правила; `NULL` во времени при заданной дате — что
серия вседневная. Если слот задан, следующие вхождения после выполнения и в
календаре получают тип срока и время из слота.

**Сетка от якоря.** Следующая дата daily/monthly/yearly с интервалом больше 1
считается по сетке от `anchor_date`, а не как «срок + интервал». У строки со
сроком вне сетки (например, `anchor_date` задан через API) следующий срок может
сдвинуться к ближайшему вхождению сетки.

### Алгоритм

1. Взять локальную дату текущего вхождения в `recurrence_timezone`.
2. Для `daily`: прибавить `interval` дней.
3. Для `weekly`: перебрать дни после текущего; найти следующий день из
   `weekdays`; при переходе через неделю прибавить `interval` недель.
4. Для `monthly`: прибавить `interval` месяцев. При `anchor_day` сохранить день
   из якоря; если дня нет — перейти к следующему месяцу (пропуск). При
   `last_day` взять последний день получившегося месяца. Срок новой серии с
   `last_day` — последний день месяца указанной даты.
5. Для `yearly`: прибавить `interval` лет; сохранить месяц/день якоря; если
   даты нет (29 февраля) — пропустить год.
6. Если `until` задан и следующая дата позже — серия завершена.
7. Повторять шаги 2–6, пока вхождение не окажется строго позже максимума из
   текущего срока, слота вхождения и момента завершения (просроченная серия не
   порождает вхождений в прошлом).
8. Сохранить новый срок; для timed-задачи — в UTC с учётом timezone. Если
   слот вхождения задан, тип срока и время суток берутся из слота.

### Примеры

| Правило | Якорь | Вхождения |
| --- | --- | --- |
| weekly, Tue/Thu, interval 1 | 2026-11-03 (Tue) | 3, 5, 10, 12, 17, 19 ноября… |
| monthly, 31, interval 1 | 2026-01-31 | 31 янв, 31 мар, 31 мая, 31 июл, 31 авг, 31 окт, 31 дек… |
| monthly, `last_day`, interval 1 | 2026-01-15 (срок → 31 янв) | 31 янв, 28 фев, 31 мар, 30 апр, 31 мая… |
| yearly, 29 Feb, interval 1 | 2024-02-29 | 2024, 2028, 2032… |
| daily, interval 3 | 2026-11-01 | 1, 4, 7, 10 ноября… |
| weekly, Mon, until 2026-12-31 | 2026-11-02 | последнее вхождение 28 декабря |

### Завершение и отмена

- Завершение фиксирует вхождение в `item_events` с прежним сроком.
- Если следующее вхождение есть, задача остаётся `open` с новым сроком.
- Если серия закончилась, задача становится `done`.
- Повторное открытие восстанавливает прежний срок из последнего события.
- Редактирование правила меняет всю серию; завершённые вхождения в журнале не
  переписываются.
- Перенос текущего вхождения — единственное исключение: меняет только срок, не
  трогая якорь и правило. Календарь показывает перенесённое вхождение на новом
  сроке и не показывает вхождения правила не позже максимума из нового срока и
  слота.

## 8. Часовые пояса и DST

- Пользователь вводит срок в своём часовом поясе; API принимает ISO 8601 с
  offset или timezone.
- `due_at` хранится в UTC; `due_date` — календарная дата.
- Отображение — в timezone пользователя, затем household.
- Повторения считаются по локальному настенному времени: 09:00 остаётся 09:00
  при смене DST.
- Несуществующее локальное время (весной) сдвигается вперёд до первого
  существующего часа.
- Неоднозначное локальное время (осенью) трактуется как первое вхождение
  (летнее смещение).
- Вседневная задача не меняет дату при смене смещения.

Пример: `Europe/Berlin`, 2026-03-29, 02:30 не существует → 03:00.
`Europe/Berlin`, 2026-10-25, 02:30 существует дважды → выбирается первое
(02:30 CEST).

## 9. Поиск

- `search_vector` — генерируемая колонка из `title` и `notes` с конфигурацией
  `simple`.
- GIN-индекс по `search_vector`; `pg_trgm` GIN по `title` создаётся при
  наличии расширения.
- Теги и подзадачи участвуют в поиске через join / `EXISTS`.
- **Единый `FilterSpec`** (`MAX_QUERY = 200` символов, без NUL): `status`
  (`open`/`done`/`all`), `list_kind` (`tasks`/`shopping`/`checklist`/`events`),
  `list_id`, `assignee` (`any`/`mine`/`unassigned`/`user(uuid)`), мультивыбор
  `priorities`, мультивыбор `tags` (логика `AND`, ≤10 тегов до дедупликации,
  1..32 символа), относительный пресет `due` (`DuePreset`), диапазон
  `[due_from, due_to)` и `sort` (`SearchSort`). `due` несовместим с
  `due_from`/`due_to`; `assignee = mine` несовместим с `list_kind != tasks`.
- **6 пресетов `DuePreset`** (`overdue`, `today`, `tomorrow`, `next_7_days`,
  `no_due`, `has_due`): границы вычисляются в Rust из явного `now` через
  DST-безопасный `domain::events::start_of_day` в целевом часовом поясе
  `viewer_tz` (личный пояс при `mine_for`/`user_id` или в Telegram с fallback
  на `household.timezone`) и `household_today` для вседневных событий. В SQL
  выполняется раздельное сравнение `due_at` и `due_date` (использует
  `items_due_idx` и `items_due_date_idx`). `overdue` всегда исключает
  `ListKind::Events` и вседневные задачи на сегодня; `today` охватывает весь
  локальный календарный день; `today`/`tomorrow`/`next_7_days` исключают уже
  прошедшие события (`events`).
- **5 режимов `SearchSort`:** `default` (при непустом `q` — `rank DESC,
  sort_due ASC, id ASC`; без `q` — `sort_due ASC, id ASC`), `due_asc`,
  `priority_desc`, `created_desc`, `updated_desc`. Поле `rank` вычисляется во
  всех режимах.
- **Расширенный `SearchCursor`** (base64url JSON): включает `sort`,
  `has_query` и якоря выбранной сортировки (`rank`, `due`, `priority`,
  `created_at`, `updated_at`, `id`); несовместимые курсоры отклоняются (`422`),
  legacy-курсоры `v0.3.2` (`{rank, due, id}`) остаются совместимыми в
  `default`.
- **Построитель запросов (`sqlx::QueryBuilder`):** общий конструктор `WHERE`
  обслуживает две проекции — курсорную `items::search` (1..50, для REST API) и
  постраничную `items::list_filtered_page` (`COUNT(*)` + `LIMIT/OFFSET` без
  потолка 50, для Telegram UI).
- Удалённые элементы, удалённые и архивные списки и (по умолчанию) выполненные
  исключаются.
- Русская морфология: `simple` не делает стемминг; подстроки ищутся через
  `strpos(lower(...))`, поэтому поиск работает и без `pg_trgm`.

## 10. Мягкое удаление и retention

| Данные | Срок | Механизм |
| --- | --- | --- |
| `items.deleted_at` | 30 дней | purge job. |
| `lists.deleted_at` | 30 дней | purge job + каскад. |
| `households.deleted_at` | 30 дней | purge job. |
| `telegram_updates` (processed, dead) | 7 дней | retention job. |
| `capture_jobs` (finished) | 7 дней | retention job. |
| `capture_drafts` | 30 дней | retention job. |
| `capture_requests` | 30 дней | retention job вместе с черновиками. |
| `bulk_operations` | 30 дней (`drafts_cutoff`, `RETENTION_DRAFTS_DAYS`) | retention job (`purged_bulk_operations`). |
| `llm_runs` | 90 дней | retention job. |
| `item_events` | 365 дней | retention job. |
| `outbox` sent, skipped, dead | 30 дней от `sent_at`/`dead_at` (для `skipped` — от `created_at`), не меньше 48 часов | retention job. |
| `notification_deliveries` (sent, cancelled) | 30 дней (не меньше 48 часов; для `kind = 'reminder'` — не меньше 9 дней; `sent` не удаляются, пока жива их строка `outbox`; `at:%`/`%#overdue:%` защищены для открытых задач и `at:%` для не прошедших событий) | retention job. |
| `notification_batches` без доставок | 30 дней | retention job. |
| `invites` (used, revoked, expired) | 365 дней | retention job. |
| `audit_events` | 365 дней | retention job. |

Purge удаляет связанные подзадачи, теги, события, черновики и сохранённые
виды (`ON DELETE CASCADE`). Личные `saved_views` удаляются физически сразу в
транзакции `members::detach` при выходе или удалении участника. Отменить
удаление после истечения срока нельзя: данные удалены физически.

## 11. Транзакции

| Операция | Границы |
| --- | --- |
| Применение черновика | Все элементы + события + outbox. |
| Завершение задачи | Статус + событие + следующий срок. |
| Очистка выполненных | Все выбранные элементы + события. |
| Удаление участника | Назначения + приглашения + доступ + личные `saved_views`. |
| Подтверждение приглашения | Использование кода + создание пользователя. |
| Создание household | Household + owner + три списка + 11 стартовых отделов покупок. |
| Отправка уведомления | `notification_deliveries` + outbox. |

## 12. Индексы

```sql
-- items
CREATE INDEX items_household_list_status_idx
  ON items (household_id, list_id, status) WHERE deleted_at IS NULL;
CREATE INDEX items_household_assignee_idx
  ON items (household_id, assignee_user_id, status) WHERE deleted_at IS NULL;
CREATE INDEX items_due_idx
  ON items (household_id, due_at) WHERE deleted_at IS NULL AND due_at IS NOT NULL;
CREATE INDEX items_due_date_idx
  ON items (household_id, due_date) WHERE deleted_at IS NULL AND due_date IS NOT NULL;
CREATE INDEX items_search_idx ON items USING gin (search_vector);
CREATE INDEX items_capture_idx
  ON items (capture_id) WHERE capture_id IS NOT NULL;

-- captures
CREATE UNIQUE INDEX capture_idempotency_idx
  ON capture_drafts (household_id, source, idempotency_key)
  WHERE idempotency_key IS NOT NULL;
CREATE INDEX capture_source_applied_idx
  ON capture_drafts (household_id, source, applied_at DESC);
-- UNIQUE (household_id, source, idempotency_key) объявлен ограничением
-- таблицы capture_requests.

-- tags
CREATE UNIQUE INDEX tags_household_lower_name_idx
  ON tags (household_id, lower(name));

-- queues
CREATE INDEX telegram_updates_ready_idx
  ON telegram_updates (available_at, update_id) WHERE status = 'pending';
CREATE INDEX outbox_pending_idx
  ON outbox (chat_id, seq) WHERE status = 'pending';
CREATE INDEX notification_deliveries_pending_idx
  ON notification_deliveries (scheduled_at) WHERE status = 'pending';
-- 0026: выборка шага синхронизации отправленных уведомлений.
CREATE INDEX notification_deliveries_sent_idx
  ON notification_deliveries (updated_at) WHERE status = 'sent';
-- 0028: выборки синхронизации по sent_at, связь доставок с outbox и поиск по (chat_id, message_id).
CREATE INDEX outbox_sent_at_idx
  ON outbox (sent_at) WHERE status = 'sent';
CREATE INDEX notification_deliveries_outbox_seq_idx
  ON notification_deliveries (outbox_seq) WHERE outbox_seq IS NOT NULL;
CREATE INDEX outbox_chat_message_idx
  ON outbox (chat_id, message_id) WHERE message_id IS NOT NULL;
-- UNIQUE NULLS NOT DISTINCT (user_id, item_id, occurrence_key, kind)
-- объявлен в 0008 как ограничение таблицы, а не отдельный индекс.

-- events
CREATE INDEX item_events_item_created_idx
  ON item_events (item_id, created_at DESC);

-- saved_views (0030)
CREATE UNIQUE INDEX saved_views_household_name_uq
  ON saved_views (household_id, lower(name))
  WHERE scope = 'household';
CREATE UNIQUE INDEX saved_views_personal_name_uq
  ON saved_views (household_id, owner_user_id, lower(name))
  WHERE scope = 'personal';
CREATE INDEX saved_views_household_scope_idx
  ON saved_views (household_id, scope, owner_user_id, created_at, id);

-- bulk_operations (0031)
CREATE INDEX bulk_operations_household_created_idx
  ON bulk_operations (household_id, created_at DESC);
CREATE INDEX bulk_operations_created_at_idx
  ON bulk_operations (created_at);

-- shopping_categories, shopping_stores, shopping_store_categories,
-- shopping_category_memory, items.category_id (0032)
CREATE UNIQUE INDEX shopping_categories_household_name_uq
  ON shopping_categories (household_id, lower(name));
CREATE INDEX shopping_categories_household_pos_idx
  ON shopping_categories (household_id, position, id);
CREATE UNIQUE INDEX shopping_stores_household_name_uq
  ON shopping_stores (household_id, lower(name));
CREATE INDEX shopping_store_categories_order_idx
  ON shopping_store_categories (store_id, position, category_id);
CREATE INDEX shopping_category_memory_updated_idx
  ON shopping_category_memory (household_id, updated_at, normalized_title);
CREATE INDEX items_shopping_category_idx
  ON items (household_id, list_id, category_id)
  WHERE deleted_at IS NULL;

-- flexible reminders (0033)
CREATE INDEX idx_items_remind_at_open
  ON items (remind_at)
  WHERE status = 'open' AND deleted_at IS NULL AND remind_at IS NOT NULL;
```

## 13. Миграции

- Инструмент: `sqlx migrate`.
- Имена: `0001_init.sql`, `0002_indexes.sql`, `0003_identity.sql`, …,
  `0030_saved_views.sql`, `0031_bulk_operations.sql`,
  `0032_shopping_categories.sql`, `0033_flexible_reminders.sql`.
- Применяются при старте под `pg_advisory_lock` или командой `tasklerq migrate`.
- Схема expand/contract: добавление → двойная запись/чтение → удаление в
  следующем релизе. Например, `0030_saved_views.sql`, `0031_bulk_operations.sql`,
  `0032_shopping_categories.sql` (PG 15+, `ON DELETE SET NULL (category_id)`
  и `gen_random_uuid()`) и `0033_flexible_reminders.sql` (nullable-колонки
  `items.{reminder_mode, reminder_offsets, remind_at}`, `CHECK`-ограничения,
  `idx_items_remind_at_open` и `notification_deliveries.digest_view_id` без FK)
  строго аддитивны и позволяют откатить образ на предыдущую схему
  (`MIGRATOR.set_ignore_missing(true)`).
- Откат приложения — на предыдущий образ; схема остаётся совместимой.
- Разрушительные изменения не выполняются в одном релизе с кодом, который
  перестаёт использовать старые поля.
- Перед обновлением — backup.

## 14. Открытые вопросы

Открытых вопросов по модели данных нет:

- `pg_trgm` создаётся при наличии расширения; подстроки ищутся через
  `strpos`, поэтому поиск работает и без него;
- развёртывание использует PostgreSQL 18, минимум — 15 из-за
  `UNIQUE NULLS NOT DISTINCT`;
- `raw_text` хранится вместе с черновиком 30 дней (`RETENTION_DRAFTS_DAYS`);
- экспорт JSON реализован командой `tasklerq admin export`.
