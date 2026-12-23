# Design

## Context

Сейчас поиск в Tasklerq построен вокруг `SearchFilters` ([`src/domain/search.rs`](file:///home/stellalupus/work_home/tasklerq/src/domain/search.rs)), ручной сборки SQL-строки с позиционными `$1..$16` ([`src/storage/repositories/items/find.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/find.rs)), `axum::extract::Query<SearchQuery>` ([`src/http/api/search.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/search.rs)) и экрана `Screen::Results` ([`src/telegram/bot/screens.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/screens.rs)), который открывает в боте только `q` и `status` с потолком 50 строк.

Ключевые технические ограничения существующей кодовой базы:
- Обратный откат тегом на образ `v0.3.2`: БД-миграции строго аддитивные (`MIGRATOR.set_ignore_missing(true)` в [`src/storage/migrations.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/migrations.rs)), `Screen` не использует `deny_unknown_fields` ([`src/telegram/bot/model.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/model.rs)), а неизвестные варианты `Screen`/`Form`/`Action` безопасно деградируют в `Screen::Menu` / «Это действие уже неактуально.» ([`src/telegram/bot/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/mod.rs)).
- `conversation_states` хранит ровно одну строку на `chat_id` с `FORM_TTL = 15 минут`, очищается на каждом `Action::Go { to }` при `to != Screen::Form` и обрабатывается в `on_text` *до* `active_screen`/`routing::route` ([`src/telegram/bot/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/mod.rs)); зато `callback_tokens.payload` и `telegram_views.state` имеют тип `jsonb` без 64-байтного лимита Telegram (`callback_data` всегда `t:<16-char>`).
- Разовые события (`ListKind::Events`) остаются `status = 'open'` навсегда ([`src/storage/repositories/items/stats.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/stats.rs)), а конец вседневного события считается в часовом поясе household ([`src/domain/events.rs`](file:///home/stellalupus/work_home/tasklerq/src/domain/events.rs)).
- В [`Cargo.toml`](file:///home/stellalupus/work_home/tasklerq/Cargo.toml) подключены `axum = "0.8.9"` (без `axum-extra`) и `url = "2.5.9"`; `serde_urlencoded` не поддерживает повторяющиеся query-ключи (`?tag=a&tag=b`), а запятые в тегах не запрещены ([`src/domain/validation.rs`](file:///home/stellalupus/work_home/tasklerq/src/domain/validation.rs)).
- Маршруты `/api/v1/*` регистрируются в [`src/http/api/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/mod.rs); JSON-конверт ошибок `{"error":{...}}` обеспечивается экстрактором `ApiJson` (сейчас в [`src/http/api/capture/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/capture/mod.rs)).
- Интеграционные API-токены имеют `AuthContext.actor.user_id = None` и `actor_type = HomeAssistant`, поэтому `access::require_user`/`require_owner` их отвергают ([`src/auth/access.rs`](file:///home/stellalupus/work_home/tasklerq/src/auth/access.rs)).
- `members::detach` выполняет мягкое удаление `users` (`deleted_at`), и `retention` не удаляет `users` отдельно ([`src/storage/repositories/members.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/members.rs), [`src/jobs/retention.rs`](file:///home/stellalupus/work_home/tasklerq/src/jobs/retention.rs)).

## Goals / Non-Goals

**Goals:**
- Спроектировать единый сериализуемый доменный `FilterSpec` и параметризованный SQL-построитель на `sqlx::QueryBuilder`, пригодный для `GET /api/v1/search`, `saved_views`, Telegram UI (без потолка 50) и будущего change `0025` (`matching_ids`).
- Обеспечить DST-безопасный, индекс-дружественный и детерминированно тестируемый (через явный `now: DateTime<Utc>`) расчёт относительных сроков (`overdue`, `today`, `tomorrow`, `next_7_days`, `no_due`, `has_due`) с корректной семантикой для вседневных задач и событий `ListKind::Events`.
- Ввести таблицу `saved_views` (миграция `0030_saved_views.sql`) с жёсткой tenant- и user-изоляцией на уровне БД и репозитория, полной поддержкой в Telegram UI, REST API v1 и `admin::export`.
- Сохранить полную обратную совместимость `GET /api/v1/search`, существующий контракт `next_cursor`, быстрый сценарий `🔎 Поиск → текст` (`«Что ищем?»`) и безопасный откат тегом на `v0.3.2`.

**Non-Goals:**
- Массовый выбор и массовые мутации элементов (`0025`), категории покупок (`0026`), гибкие напоминания (`0027`), импорт JSON.
- Встраивание фильтров в канонические `Screen::List` и `Screen::Mine`.
- Изменение `capture-v4` / `Capture-0.8B` или Python-кода `tasklerq-ha`.

## Decisions

### 1. Единый `FilterSpec`, валидация и JSON-схема хранения

В [`src/domain/search.rs`](file:///home/stellalupus/work_home/tasklerq/src/domain/search.rs) вводится константа `pub const MAX_QUERY: usize = 200` (переиспользуется в [`src/telegram/bot/forms/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/forms/mod.rs) вместо прежних `100`) и сериализуемый тип `FilterSpec` (с `#[serde(default)]` на всех опциональных полях для прямой и обратной совместимости JSONB в `saved_views.filter_json` и `telegram_views`):

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
    #[serde(default)]
    pub status: StatusQuery,          // Open (default) | Done | All
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_kind: Option<ListKind>,  // tasks | shopping | checklist | events
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_id: Option<Uuid>,
    #[serde(default)]
    pub assignee: AssigneeFilter,     // Any (default) | Mine | Unassigned | User(Uuid)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub priorities: Vec<ItemPriority>,// дедуплицируется; порядок не важен
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,            // нормализуется через validation::normalize_tags
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<DuePreset>,       // Overdue | Today | Tomorrow | Next7Days | NoDue | HasDue
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_from: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_to: Option<DateTime<Utc>>,
    #[serde(default)]
    pub sort: SearchSort,             // Default | DueAsc | PriorityDesc | CreatedDesc | UpdatedDesc
}
```

Правила нормализации и валидации `FilterSpec::normalize_and_validate()`:
- `q`: `trim()`, пустая строка → `None`; длина по `chars().count() > MAX_QUERY` (200) → `DomainError::Validation` (`422`).
- `tags`: прогоняются через `validation::normalize_tags` ([`src/domain/validation.rs`](file:///home/stellalupus/work_home/tasklerq/src/domain/validation.rs)): проверка `tags.len() <= MAX_TAGS` (10) *до* дедупликации, затем для каждого элемента `normalize_text(tag, MAX_TAG /* 32 */, "tag")?.to_lowercase()` (отклоняет пустые теги, >32 символов и управляющие символы) и дедупликация. *(В `GET /api/v1/search` пустые/пробельные значения `?tag=` отфильтровываются ДО передачи в `FilterSpec`, чтобы сохранить обратную совместимость с [`docs/ha-api.md`](file:///home/stellalupus/work_home/tasklerq/docs/ha-api.md), тогда как в `POST`/`PATCH /api/v1/views` пустой элемент массива `tags` отклоняется с `422`.)*
- `priorities`: дедупликация с сохранением порядка.
- `due.is_some()` и (`due_from.is_some()` || `due_to.is_some()`) → `DomainError::Validation` (`422`).
- `due_from >= due_to` допускается и возвращает пустую выборку `200 OK` (сохраняется текущее поведение `GET /api/v1/search`).
- `assignee == AssigneeFilter::Mine` при `list_kind.is_some_and(|k| k != ListKind::Tasks)` → `DomainError::Validation` (`422`), так как предикат «Моих задач» включает только `l.kind = 'tasks'`.
- Конфликты query-параметров (`unassigned=true` с `assignee_user_id` или `mine_for`, `mine_for` с `assignee_user_id`) проверяются на уровне разбора query в `src/http/api/search.rs`, поскольку внутри `FilterSpec` поле `assignee: AssigneeFilter` — единый enum, где они непредставимы.
- `SearchFilters` оборачивает `spec: FilterSpec`, `viewer_user_id: Option<Uuid>` (для разрешения `AssigneeFilter::Mine`), `limit: i64` (`1..=50`), `cursor: Option<SearchCursor>`.

### 2. Расчёт относительных пресетов `DuePreset`, часовые пояса и `ListKind::Events`

Границы вычисляются в Rust один раз на запрос из явного `now: DateTime<Utc>`, целевого пояса `viewer_tz: Tz` и пояса household `household_tz: Tz`:
- Выбор `viewer_tz`: в Telegram — `ctx.tz`; в `GET /api/v1/search` при `mine_for` — `users.timezone` этого участника (fallback `household.timezone`), иначе `household.timezone`; в `GET /api/v1/views/{id}/items` при `?user_id=` — `users.timezone` этого участника (fallback `household.timezone`), иначе `household.timezone`.
- Единообразно `viewer_tz` используется для `DuePreset`, `parse_due_bound` (`due_from`/`due_to`) и `sort_due` (`(i.due_date::timestamp AT TIME ZONE $viewer_tz)`), чтобы в одном запросе все вычисления дат шли в одном поясе.
- Локальные границы считаются через `domain::events::start_of_day` ([`src/domain/events.rs`](file:///home/stellalupus/work_home/tasklerq/src/domain/events.rs)), который корректно обрабатывает переходы DST с отсутствующей местной полуночью (`00:00 → 01:00`):
  - `today = now.with_timezone(&viewer_tz).date_naive()`
  - `tomorrow = today + 1 day`, `day_after = today + 2 days`, `plus_7 = today + 7 days`
  - `today_start = start_of_day(viewer_tz, today)`, `tomorrow_start = start_of_day(viewer_tz, tomorrow)`, `day_after_start = start_of_day(viewer_tz, day_after)`, `plus_7_start = start_of_day(viewer_tz, plus_7)`
  - `household_today = now.with_timezone(&household_tz).date_naive()`

Предикаты в SQL (раздельное сравнение `due_at` и `due_date`, использует `items_due_idx` / `items_due_date_idx`):
- **Событие ещё не прошло (`event_not_past`):**
  ```sql
  (
    (i.due_at IS NOT NULL AND COALESCE(i.end_at, i.due_at + interval '1 hour') > $now)
    OR
    (i.due_at IS NULL AND i.due_date IS NOT NULL AND COALESCE(i.end_date, i.due_date) >= $household_today)
  )
  ```
  Реальный UTC-момент `now` при переводе в `household_tz` всегда попадает на существующий местный час `>= start_of_day(household_tz, household_today)`, поэтому для вседневных событий `COALESCE(i.end_date, i.due_date) >= $household_today` точно эквивалентно `effective_end(..., household_tz) > now` даже на сутках перевода DST (включая пояса с отсутствующей местной полуночью).
- **`Overdue`:**
  `l.kind <> 'events' AND ((i.due_at IS NOT NULL AND i.due_at < $now) OR (i.due_at IS NULL AND i.due_date IS NOT NULL AND i.due_date < $today))`
- **`Today`** *(осознанно включает весь локальный календарный день `[today_start, tomorrow_start)` — сегодняшняя задача на 09:00 остаётся в фильтре «На сегодня» в 10:00, пересекаясь с `Overdue`, в отличие от счётчика «На сегодня» в главном меню из `stats.rs:89`)*:
  - при `l.kind <> 'events'`: `(i.due_at >= $today_start AND i.due_at < $tomorrow_start) OR (i.due_at IS NULL AND i.due_date = $today)`
  - при `l.kind = 'events'`: `event_not_past` AND `((i.due_at IS NOT NULL AND i.due_at < $tomorrow_start) OR (i.due_at IS NULL AND i.due_date <= $today))`
- **`Tomorrow`** (`[tomorrow_start, day_after_start)`):
  - при `l.kind <> 'events'`: `(i.due_at >= $tomorrow_start AND i.due_at < $day_after_start) OR (i.due_at IS NULL AND i.due_date = $tomorrow)`
  - при `l.kind = 'events'`: `event_not_past` AND `((i.due_at IS NOT NULL AND i.due_at < $day_after_start AND COALESCE(i.end_at, i.due_at + interval '1 hour') > $tomorrow_start) OR (i.due_at IS NULL AND i.due_date <= $tomorrow AND COALESCE(i.end_date, i.due_date) >= $tomorrow))`
- **`Next7Days`** (7 календарных дней, включая весь сегодняшний день: `[today_start, plus_7_start)` / `due_date IN [today, today + 6]`):
  - при `l.kind <> 'events'`: `(i.due_at >= $today_start AND i.due_at < $plus_7_start) OR (i.due_at IS NULL AND i.due_date >= $today AND i.due_date < $plus_7)`
  - при `l.kind = 'events'`: `event_not_past` AND `((i.due_at IS NOT NULL AND i.due_at < $plus_7_start) OR (i.due_at IS NULL AND i.due_date < $plus_7))`
- **`NoDue`:** `i.due_at IS NULL AND i.due_date IS NULL`
- **`HasDue`:** `i.due_at IS NOT NULL OR i.due_date IS NOT NULL`

Для детерминированного тестирования временных пресетов и часовых поясов функции `items::search` и `items::list_filtered_page` принимают явный `now: DateTime<Utc>` (в боте передаётся `ctx.now`), а в `AppState` ([`src/http/router.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/router.rs)) добавляется источник времени `clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>` (по умолчанию `Utc::now`, в тестах подменяется через `with_clock`).

### 3. Параметризованный SQL-построитель, сортировки и `SearchCursor`

[`src/storage/repositories/items/find.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/find.rs) переводится с ручных `$1..$16` на `sqlx::QueryBuilder<'_, Postgres>` с общим методом добавления `WHERE`-условий по `FilterSpec`. Из него строятся две проекции (и зарезервирована третья для `0025`):
1. `items::search` — курсорная пагинация `1..=50` для REST API с сохранением контракта `next_cursor` (`rows.len() == limit` → `Some(next_cursor)`).
2. `items::list_filtered_page` — `COUNT(*)` + `LIMIT page_size OFFSET page * page_size` для Telegram UI (без потолка 50 и без гидрации чужих страниц; clamp страницы при удалении элементов между кликами).
3. *(Задел для `0025`)* — повторное использование того же `WHERE`-билдера для `matching_ids`.

Сортировки и расчёт `rank`:
- Во всех 5 режимах сортировки поле `rank: f64` (`SearchItemResponse.rank`) продолжает вычисляться прежней формулой (`ts_rank` + бонус `1.0` за подстроку в `title` при непустом `q`; `0.0` при пустом `q`).
- `SearchSort::Default`: при непустом `q` — `rank DESC, sort_due ASC, id ASC`; при пустом `q` — `sort_due ASC, id ASC` (100% совместимо с существующим `GET /api/v1/search` и legacy-курсорами `v0.3.2`).
- `SearchSort::DueAsc`: `sort_due ASC, priority DESC, id ASC` (PG enum `item_priority` уже упорядочен `low < normal < high < urgent`, поэтому `priority DESC` ставит `urgent` первым).
- `SearchSort::PriorityDesc`: `priority DESC, sort_due ASC, id ASC`.
- `SearchSort::CreatedDesc`: `created_at DESC, id DESC`.
- `SearchSort::UpdatedDesc`: `updated_at DESC, id DESC`.

Структура `SearchCursor` (base64url JSON):
```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchCursor {
    #[serde(default)]
    pub sort: SearchSort,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_query: Option<bool>,
    #[serde(default)]
    pub rank: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<ItemPriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    pub id: Uuid,
}
```
Проверка курсора в `items::search`:
- `cursor.sort != filters.spec.sort` → `DomainError::Validation` (`422`).
- При `SearchSort::Default`: если `cursor.has_query` равен `Some(flag)` и `flag != query.is_some()` → `DomainError::Validation` (`422`). Legacy-курсор `v0.3.2` (`{"rank":...,"due":...,"id":...}`, без `sort` и `has_query`) десериализуется с `sort = Default, has_query = None, due = Some(...)` и остаётся валидным для `Default`. Новые курсоры всегда заполняют `has_query = Some(query.is_some())`.
- Отсутствие обязательных для выбранного `sort` полей-якорей (`due` для `Default`/`DueAsc`/`PriorityDesc`, `priority` для `DueAsc`/`PriorityDesc`, `created_at` для `CreatedDesc`, `updated_at` для `UpdatedDesc`) → `DomainError::Validation` (`422`).

### 4. Миграция `0030_saved_views.sql` и жизненный цикл

```sql
CREATE TABLE saved_views (
    id            UUID PRIMARY KEY,
    household_id  UUID NOT NULL REFERENCES households(id) ON DELETE CASCADE,
    scope         TEXT NOT NULL CHECK (scope IN ('household', 'personal')),
    owner_user_id UUID,
    name          TEXT NOT NULL CHECK (char_length(btrim(name)) BETWEEN 1 AND 64),
    filter_json   JSONB NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT saved_views_scope_owner_chk CHECK (
        (scope = 'personal' AND owner_user_id IS NOT NULL)
        OR (scope = 'household' AND owner_user_id IS NULL)
    ),
    CONSTRAINT saved_views_owner_household_fk
        FOREIGN KEY (owner_user_id, household_id)
        REFERENCES users (id, household_id)
        ON DELETE CASCADE
);

CREATE UNIQUE INDEX saved_views_household_name_uq
    ON saved_views (household_id, lower(name))
    WHERE scope = 'household';

CREATE UNIQUE INDEX saved_views_personal_name_uq
    ON saved_views (household_id, owner_user_id, lower(name))
    WHERE scope = 'personal';

CREATE INDEX saved_views_household_scope_idx
    ON saved_views (household_id, scope, owner_user_id, created_at, id);
```

Ключевые гарантии репозитория `src/storage/repositories/saved_views.rs`:
- **Нормализация имени:** `validation::normalize_text(name, 64, "saved view name")?` до записи и проверки уникальности (обрезка пробелов и отсечение управляющих символов; `" Дача "` и `"Дача"` совпадают в `lower(name)`).
- **Сериализация лимита 20 видов и коды ошибок:** перед `INSERT` в транзакции берётся `SELECT id FROM households WHERE id = $1 FOR NO KEY UPDATE` (для `household`) или `SELECT id FROM users WHERE id = $1 AND household_id = $2 AND deleted_at IS NULL FOR NO KEY UPDATE` (для `personal` — если строка отсутствует из-за гонки с `detach`, возвращается `DomainError::Validation`, а не `NotFound`, чтобы API стабильно возвращал `422` для неактивного `owner_user_id`). Превышение лимита `COUNT(*) >= 20` и нарушение уникального индекса `lower(name)` возвращают `DomainError::Conflict` (`409 Conflict`, единообразно с `lists::create` в [`src/storage/repositories/lists.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/lists.rs)).
- **Валидация при записи vs мягкая деградация при чтении:**
  - В `saved_views::create` и в `saved_views::update`, **только когда передан `filter: Some(...)`**, проверяется `filter.normalize_and_validate()`, существование и видимость `filter.list_id` через `lists::get_visible` (исключает и удалённые, и архивные списки, плюс проверка совпадения `list.kind` с `filter.list_kind`, если оба заданы) и активность `filter.assignee = User(uid)` через `users::get` (`422` при нарушении).
  - При `PATCH` только с `name` (`filter: None`) хранимый `filter_json` **не перевалидируется**, поэтому вид с устаревшей ссылкой на архивный список или ушедшего участника можно переименовать.
  - При чтении/выполнении (`get_visible`/`list`/`execute`) устаревшие ссылки не вызывают ошибок; хелпер `describe_stale_refs` в Telegram UI определяет, архивирован/удалён ли `list_id` или неактивен ли `assignee_user_id`, и выводит пояснение.
- **Очистка при выходе/удалении участника:** `members::detach` ([`src/storage/repositories/members.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/members.rs)) в той же транзакции выполняет `DELETE FROM saved_views WHERE household_id = $1 AND scope = 'personal' AND owner_user_id = $2`. Семейные виды сохраняются.
- **Экспорт (`admin::export`):** в `Export` ([`src/admin/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/admin/mod.rs)) добавляется `pub saved_views: Vec<ExportSavedView>`, выбираемый в той же `REPEATABLE READ READ ONLY` транзакции с `LEFT JOIN users u ON u.id = sv.owner_user_id WHERE sv.household_id = $1 AND (sv.scope = 'household' OR u.deleted_at IS NULL) ORDER BY sv.scope, sv.created_at, sv.id` — это гарантирует отсутствие «висячих» `personal`-видов в экспорте, даже если участника удалили во время временного отката на `v0.3.2`.

### 5. HTTP API v1 (`src/http/api/search.rs`, `views.rs`, `mod.rs`)

- **Общий `ApiJson` и регистрация маршрутов:** экстрактор `ApiJson<T>` выносится из [`src/http/api/capture/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/capture/mod.rs) в [`src/http/api/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/mod.rs), чтобы `POST /api/v1/views` и `PATCH /api/v1/views/{id}` (с `#[serde(deny_unknown_fields)]`) возвращали ошибки разбора JSON в едином JSON-конверте `422`, а не `text/plain`. Маршруты `/views`, `/views/{id}`, `/views/{id}/items` регистрируются в `api::router` ([`src/http/api/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/mod.rs)).
- **`GET /api/v1/search` (`ha:read`):**
  - Разбор строки запроса через `axum::extract::RawQuery` + `url::form_urlencoded::parse` (без новых крейтов).
  - Неизвестные query-ключи игнорируются (обратная совместимость с текущим `Query<SearchQuery>`).
  - Дубликаты одиночных ключей (`q`, `status`, `list_kind`, `list_id`, `assignee_user_id`, `mine_for`, `unassigned`, `due`, `due_from`, `due_to`, `sort`, `limit`, `cursor`) → `422`.
  - Повторяющиеся `tag` и `priority` собираются в `Vec`; пустые/пробельные `?tag=` отбрасываются до `FilterSpec::normalize_and_validate()` (обратная совместимость с `docs/ha-api.md`).
  - `unassigned`: `"true"` → `AssigneeFilter::Unassigned`, `"false"` → no-op, иное значение → `422`. Конфликты `unassigned=true` с `assignee_user_id`/`mine_for` и `mine_for` с `assignee_user_id` → `422`.
  - При `mine_for` проверяется `ensure_active_member` (`422`), затем для `DuePreset`, `due_from`/`due_to` и `sort_due` берётся личный `users.timezone` (fallback `household.timezone`).
- **Эндпоинты `/api/v1/views*` (единый query-параметр `?user_id=<uuid>`):**
  - `GET /api/v1/views` (`ha:read`, опциональный `?user_id=<uuid>`): без `user_id` — только `household`-виды; с `user_id` — `ensure_active_member` (`422` иначе), затем `household` + `personal` этого участника.
  - `POST /api/v1/views` (`ha:write`, `ApiJson<CreateSavedViewRequest>` `{ name, scope, owner_user_id?, filter }`, ответ `201`):
    - `scope = personal` требует `owner_user_id` и `ensure_active_member` (иначе `422`);
    - `scope = household` отклоняет `owner_user_id.is_some()` с `422`;
    - дубликат `lower(name)` или 21-й вид в области → `409 Conflict`.
  - `GET /api/v1/views/{id}` (`ha:read`), `PATCH /api/v1/views/{id}` (`ha:write`, `ApiJson<UpdateSavedViewRequest>` с `#[serde(deny_unknown_fields)]` `{ name?, filter? }`), `DELETE /api/v1/views/{id}` (`ha:write`, `204`), `GET /api/v1/views/{id}/items` (`ha:read`, `?user_id=&limit=&cursor=`):
    - **Строгий порядок проверок (исключает утечку факта существования личного вида):**
      1. Проверка scope (`ha:read`/`ha:write`, `403`): для `POST`/`PATCH /api/v1/views*` проверка `ha:write` выполняется в `FromRequestParts`-экстракторе (по образцу `CaptureAuth` в [`src/http/api/capture/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/capture/mod.rs)) **до** `ApiJson<T>`, чтобы `403` предшествовал `422`/`415`/`413`.
      2. Разбор синтаксиса UUID для `{id}` (через `Path<String>` + `parse_uuid`, чтобы невалидный UUID давал JSON `422`, а не `400 text/plain`), опционального `user_id` и `limit: Option<String>` (`422`).
      3. Если `user_id` передан — `ensure_active_member` (`422` для чужого/удалённого/несуществующего).
      4. Загрузка вида по `(household_id, id)` и проверка видимости `personal` (`scope == Personal => user_id == Some(owner_user_id)`): при отсутствии вида или несовпадении/отсутствии `user_id` — немедленный **`404`** (*до* проверки `mine`!).
      5. Только для `/items`: если `view.filter.assignee == AssigneeFilter::Mine` и `user_id.is_none()` → **`422`**; иначе выполнение `items::search` с `viewer_tz` этого `user_id` (или `household.timezone` при `user_id = None`).
  - Доступ к `household`-видам не вызывает `access::require_user`/`require_owner`, поэтому работает для интеграционных токенов (`ha:read`/`ha:write`).

### 6. Telegram UI, состояния экранов, крошки и совместимость отката

- **Главное меню ([`src/telegram/bot/screens.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/screens.rs)):** 4-й ряд становится `.row(vec![go("📌 Виды", Screen::Views { page: 0 }), go("⚙️ Настройки", Screen::Settings)])` (0 новых рядов, сетка 2×4).
- **Точная таблица 4 встроенных пресетов `BuiltInPreset` (все по открытым задачам `ListKind::Tasks`, без записей в БД):**

| Пресет | `status` | `list_kind` | Доп. предикаты | `sort` |
| --- | --- | --- | --- | --- |
| `⏰ Просроченные` (`Overdue`) | `Open` | `Some(Tasks)` | `due = Some(Overdue)` | `DueAsc` |
| `🔴 Срочные и важные` (`UrgentHigh`) | `Open` | `Some(Tasks)` | `priorities = [Urgent, High]` | `PriorityDesc` |
| `👥 Общие` (`Unassigned`) | `Open` | `Some(Tasks)` | `assignee = Unassigned` | `DueAsc` |
| `📅 Без срока` (`NoDue`) | `Open` | `Some(Tasks)` | `due = Some(NoDue)` | `DueAsc` |

- **Вход в поиск и конструктор фильтров:**
  - Кнопка `🔎 Поиск` (`Action::SearchStart` из главного меню, `shopping.rs` и футера `Screen::Views`) по-прежнему открывает `Form::Search` (`«Что ищем?»`, подсказка `«Напишите запрос»`, немедленный ввод текста → `Screen::Results` — все существующие UI-тесты сохраняются без изменений), но получает вторую кнопку `[🎛 Фильтры]`, открывающую `Form::FilterBuilder` с пустым `FilterSpec`.
  - На `Screen::Results` доступны `[🎛 Фильтры]` (открывает `Form::FilterBuilder`, предзаполненный текущим `FilterSpec` результатов) и `[💾 Сохранить вид]` (открывает `Form::FilterBuilder` на шаге `SaveScope` → `SaveName`).
  - Кнопка `[➕ Новый вид]` на `Screen::Views` открывает `Form::FilterBuilder` сразу (с пустым `FilterSpec`, без обязательного `q`).
- **Новые и обновлённые варианты `Screen` ([`src/telegram/bot/model.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/model.rs)):**
  - `Screen::Views { #[serde(default)] page: u32 }` (глубина 2) — на странице 0 сверху 4 встроенных пресета (2×2), ниже пользовательские виды household (`Семейные`, затем `Мои`) с единой пагинацией по 8 видов на страницу (`PAGE_SIZE = 8`), футер `[➕ Новый вид] [🔎 Поиск]` и `[⬅️ Назад]`.
  - `Screen::BuiltInView { preset: BuiltInPreset, page: u32 }` (глубина 3: `Виды › <Пресет>`) — постранично по 8, футер `[🎛 Фильтры]` (открывает конструктор на базе `preset.filter_spec()`, оставляя слот под будущий `☑️ Выбрать` в `0025`), навигация `[⬅️ Назад] [🏠 Меню]`.
  - `Screen::SavedView { view_id: Uuid, page: u32 }` (глубина 3: `Виды › <Название>`) — читает актуальный вид из БД на каждом рендере (показывает правки другого участника и заметку `describe_stale_refs`, если ссылка в фильтре устарела), футер `[🎛 Изменить] [🗑 Удалить]`, навигация `[⬅️ Назад] [🏠 Меню]`.
  - `Screen::ConfirmDeleteView { view_id: Uuid }` (глубина 4) — подтверждение удаления вида.
  - `Screen::Results`: сохраняет обязательные поля `query: String, status: StatusFilter, page: u32` и добавляет `#[serde(default, skip_serializing_if = "Option::is_none")] filter: Option<Box<FilterSpec>>`. Применённый фильтр хранится **исключительно в `Screen::Results`** (в `telegram_views.state` и `callback_tokens.payload`, которые являются `jsonb` без 64-байтного лимита), а `Form::FilterBuilder` в `conversation_states` существует только пока открыт сам экран конструктора (`Screen::Form`) и очищается при применении фильтра. В `screens::results` (переведённом на `items::list_filtered_page` без потолка 50) переключатели статуса `Открытые`/`Выполненные`/`Все` и `forms::search` (ввод нового `q` на `Screen::Results`) синхронно обновляют `query`/`status` и соответствующие поля внутри `filter`, не теряя остальные выбранные фильтры; кнопки `[🎛 Фильтры]` и `[💾 Сохранить вид]` показываются также на пустой выдаче. Это сохраняет работу пагинации, возврат `⬅️ Назад` из `Screen::Item`/`Form::Editor`/`Form::DueText`, 15-минутный TTL форм, `TextRoute::Search` и безопасный откат на `v0.3.2`.
- **Крошки навигации:** `trail_with_names` в [`src/telegram/bot/model.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/model.rs) расширяется подстановкой названия сохранённого вида (для заглушки `"Вид"`), а общий резолвер родительских крошек (сейчас `card::parent_list_name`) подтягивает имя родительского вида для всех дочерних экранов карточки: `card::view`, `card::due`, `card::confirm_delete`, `card::deleted` ([`src/telegram/bot/card.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/card.rs)), `screens::history` ([`src/telegram/bot/screens.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/screens.rs)) и редактора ([`src/telegram/bot/forms/editor.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/forms/editor.rs)).
- **Маршрутизация свободного текста (все 3 точки: `routing.rs`, `screens.rs`, `bot/mod.rs`):**
  - `Screen::Views`, `Screen::BuiltInView`, `Screen::SavedView`, `Screen::ConfirmDeleteView` → `TextRoute::General` (общий разбор, без подсказки меню, как на `Screen::Mine`).
  - `Screen::Results` → `TextRoute::Search` (обновляет `q` в `Screen::Results` и внутри `filter`, сохраняя остальные выбранные фильтры).
  - `Screen::Form` с `Form::FilterBuilder`: на шагах `FilterStep::Query` (подсказка `«Напишите запрос»`) и `FilterStep::SaveName` (подсказка `«Напишите название вида»`) текст записывается в форму; на всех остальных шагах конструктора текст блокируется без запуска разбора с баннером `«Сначала примените или отмените фильтр»` (аналог `EditorBlocked` с баннером `«Сначала сохраните или отмените правку»`).

## Risks / Trade-offs

- **Контракт `next_cursor` на полной странице:** `tests/integration/search.rs` проверяет, что полная страница (`rows.len() == limit`) всегда возвращает `Some(next_cursor)`. `QueryBuilder` обязан сохранять `LIMIT $limit` без смены на `limit + 1`.
- **Пересечение `DuePreset::Today` и `DuePreset::Overdue`:** сегодняшние задачи со временем до `now` входят и в `overdue`, и в `today` (в отличие от счётчика «На сегодня» в главном меню из `stats.rs:89`). Это осознанный компромисс в пользу предсказуемости фильтра «На сегодня», зафиксированный в спецификации.
- **Откат на `v0.3.2`:** неизвестные варианты `Screen`/`Form`/`Action` штатно переводят пользователя в `Screen::Menu` / «Это действие уже неактуально.» без падения воркера; возможные «сиротские» `personal`-виды участника, удалённого во время отката на `v0.3.2`, отфильтровываются в `admin::export` через `u.deleted_at IS NULL`.
- **Устаревшие ссылки в сохранённом виде:** при архивировании/удалении списка или выходе участника сохранённый вид возвращает пустую выдачу без `500`/`422`, допускает переименование через `PATCH` и показывает пояснение `describe_stale_refs` в Telegram UI.
