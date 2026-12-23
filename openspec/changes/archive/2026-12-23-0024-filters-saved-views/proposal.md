# Proposal

## Why

В Tasklerq уже работает текстовый поиск с базовыми фильтрами на уровне репозитория (`items::search`) и `GET /api/v1/search`, но в Telegram-боте пользователю доступны только текстовый запрос и переключатель статуса (с обрезкой на 50 строк), а ни бот, ни REST API не поддерживают фильтрацию по приоритету, виду списка, общим задачам без исполнителя, нескольким тегам, относительным срокам (`overdue`, `today`, `tomorrow`, `next_7_days`, `no_due`, `has_due`), альтернативные сортировки и сохранённые представления. Расширенные фильтры и сохранённые виды закрывают первый трек `v0.4` и создают единый доменный слой выборки (`FilterSpec`), поверх которого в следующем change (`0025`) будут построены массовые операции.

## What Changes

**Доменная модель фильтрации, сортировки и SQL-построитель**
- Вводится единый сериализуемый тип `FilterSpec` (с единым лимитом длины текстового запроса `MAX_QUERY = 200` для API и бота и валидацией тегов через `validation::normalize_tags`: `<= 32` символов, `<= 10` тегов) и параметризованный SQL-построитель на `sqlx::QueryBuilder` вместо ручного `format!` в `items::find`, с двумя проекциями: `search_page` (курсорная пагинация 1–50 для REST API) и `list_page` (`COUNT(*)` + постраничная выборка по `PAGE_SIZE = 8` для Telegram без потолка 50), а также с чистым стыком для будущего `matching_ids` в `0025`.
- Расширяется набор фильтров (работают и без текстового запроса `q`): `status` (`open`/`done`/`all`), `list_kind` (`tasks`/`shopping`/`checklist`/`events`), `list_id`, режим исполнителя (`any` / `mine` [свои и общие в неархивных `tasks`] / `unassigned` [только общие `assignee_user_id IS NULL`] / конкретный `assignee_user_id`), мультивыбор `priorities` (`urgent`/`high`/`normal`/`low`), мультивыбор `tags` (логика `AND`, до 10 тегов), относительные пресеты срока `due` (`overdue`, `today`, `tomorrow`, `next_7_days`, `no_due`, `has_due`) при сохранении абсолютных `due_from`/`due_to` в REST API.
- Относительные сроки вычисляются в Rust по локальному часовому поясу с раздельным сравнением `due_date` и `due_at` (DST-безопасно и с использованием btree-индексов); пресет `overdue` всегда исключает `ListKind::Events`, `today` охватывает весь локальный календарный день `[today_start, tomorrow_start)` (включая сегодняшние задачи со временем до `now`), а `today`/`tomorrow`/`next_7_days` исключают уже прошедшие события.
- Добавляются 5 режимов сортировки: `default` (при непустом `q` — `rank DESC, sort_due ASC, id ASC`; без `q` — `sort_due ASC, id ASC`, сохраняя обратную совместимость `GET /api/v1/search`), `due_asc` (`sort_due ASC, priority DESC, id ASC`), `priority_desc`, `created_desc`, `updated_desc`. `SearchCursor` включает ключ сортировки и признак наличия `q` (`has_query`, с обратной совместимостью для legacy-курсоров `v0.3.2`) и отклоняет несоответствующий курсор с `422`.

**Сохранённые виды (`saved_views`) и аддитивная миграция `0030`**
- Добавляется строго аддитивная миграция `0030_saved_views.sql` (безопасный откат на образ `v0.3.2`): таблица `saved_views` с областями видимости `personal` (личный вид участника) и `household` (семейный вид), составным FK `(owner_user_id, household_id) -> users(id, household_id)`, двумя частичными уникальными индексами по `lower(name)` и проверкой лимита 20 видов на область видимости через блокировку `FOR NO KEY UPDATE` (дубликат имени и превышение лимита 20 возвращают `409 Conflict`, единообразно с лимитом списков).
- Права: личный вид видит, редактирует и удаляет только его владелец (для чужих и для другого household возвращается `404`); семейный вид видят, создают, редактируют и удаляют все активные участники household и интеграция со scope `ha:write`. Динамический фильтр `mine` в семейном виде вычисляется персонально для каждого зрителя.
- В `members::detach` добавляется явное удаление личных `saved_views` выходящего/удаляемого участника в той же транзакции. Ссылки внутри сохранённого `FilterSpec` на удалённого участника или архивный/удалённый список деградируют мягко (пустая выборка или пояснение в UI, без `500`), а переименование вида без изменения `filter` остаётся доступным.
- В `admin::export` (`tasklerq admin export` и выгрузка в консоли `/admin`) добавляется массив `saved_views` (без секретов и токенов, с исключением личных видов мягко удалённых пользователей).

**Telegram-бот: «📌 Виды» и расширенный хаб «🔎 Поиск и фильтры»**
- В 4-м ряду главного меню рядом с `⚙️ Настройки` добавляется кнопка `📌 Виды` (`[📌 Виды] [⚙️ Настройки]`, без добавления нового ряда). Канонические экраны `Screen::List` («Задачи», «Покупки») и `Screen::Mine` («Мои задачи») не перегружаются фильтрами.
- Экран «📌 Виды» (`Screen::Views { page }`) показывает 4 встроенных быстрых пресета по открытым задачам без записей в БД (`⏰ Просроченные`, `🔴 Срочные и важные`, `👥 Общие`, `📅 Без срока`), семейные и личные сохранённые виды (пагинация по 8) и кнопки `➕ Новый вид` и `🔎 Поиск`.
- Кнопка `🔎 Поиск` сохраняет быстрый экран `«Что ищем?»` (прямой ввод текста `q`) и получает кнопку `[🎛 Фильтры]` для перехода в конструктор `Form::FilterBuilder`; на `Screen::Results` (хранящем применённый `FilterSpec` в своём состоянии) доступны `[🎛 Фильтры]` и `[💾 Сохранить вид]`, без потолка 50. Кнопка `[➕ Новый вид]` в «📌 Видах» сразу открывает `Form::FilterBuilder`.
- На экранах видов (`Screen::Views`, `Screen::BuiltInView`, `Screen::SavedView`, `Screen::ConfirmDeleteView`) свободный текст маршрутизируется в общий разбор новой задачи (`TextRoute::General`, как на `Screen::Mine`), на `Screen::Results` — обновляет `q` с сохранением остальных фильтров (`TextRoute::Search`), а в `Form::FilterBuilder` вне шагов ввода текста — блокируется с баннером без запуска разбора.

**REST API v1 (обратно совместимо с `tasklerq-ha` и `services/brain`)**
- `GET /api/v1/search` переводится на разбор параметров через `RawQuery` + `url::form_urlencoded` для поддержки повторяющихся `?tag=a&tag=b` (пустые `?tag=` по-прежнему игнорируются) и `?priority=urgent&priority=high`, новых параметров `list_kind`, `unassigned`, `due`, `sort`, с полной обратной совместимостью существующих параметров. При переданном `mine_for` личный `user.timezone` (с fallback на `household.timezone`) используется для расчёта `DuePreset`, `due_from`/`due_to` и `sort_due`.
- Добавляются эндпоинты управления и чтения сохранённых видов под `ha:read`/`ha:write`: `GET /api/v1/views`, `POST /api/v1/views`, `GET /api/v1/views/{id}`, `PATCH /api/v1/views/{id}`, `DELETE /api/v1/views/{id}`, `GET /api/v1/views/{id}/items` с единым опциональным query-параметром `?user_id=<uuid>` (для доступа к `personal`, вычисления `mine` и личного часового пояса).

## Non-goals

- Массовые операции над отфильтрованными элементами (выбор `☐/☑`, массовый перенос, назначение, удаление, батчевый undo) — отдельный change `0025`.
- Категории покупок и сортировка по магазину (`0026`), гибкие напоминания и пороги (`0027`), импорт JSON (`v0.4` позже).
- Встраивание фильтров внутрь канонических экранов `Screen::List` («Задачи», «Покупки») и `Screen::Mine` («Мои задачи»).
- Изменения контракта LLM `capture-v4`, модели `Capture-0.8B` и кода интеграции `tasklerq-ha`.
- Фильтры `has_recurrence` и `source`, а также привязка уведомлений/сводок к сохранённым видам (если понадобится — оценивается отдельно в `0027`).
- Пользовательский веб-/мобильный UI, CalDAV, групповые чаты, публичный SaaS, HA add-on.

## Capabilities

### New Capabilities

<!-- Новых capability не вводится: требования распределены по существующим доменным спецификациям. -->

### Modified Capabilities

- `task-management`: расширенные фильтры и сортировка в поиске (`list_kind`, `unassigned`, мульти-`priority`, мульти-`tag`, относительные пресеты `due` с исключением `events` из `overdue` и прошедших `events` из окон, `sort` и `has_query` в `SearchCursor`, единый лимит `q <= 200`, личный часовой пояс при `mine_for`/`user_id`), а также новые требования «Сохранённые виды» и «REST API сохранённых видов».
- `telegram-rich-ui`: кнопка `📌 Виды` в главном меню, маршрутизация свободного текста на экранах видов и в конструкторе фильтров, а также новые требования «Экран видов» и «Конструктор расширенных фильтров».
- `identity-sharing`: изоляция личных сохранённых видов между участниками одного household (`404`) и явная очистка личных сохранённых видов при удалении или выходе участника.
- `admin-console`: включение `saved_views` в JSON-выгрузку household (`tasklerq admin export` и выгрузка в консоли).

*(Примечание: для `home-assistant-bridge` дельта-спека не требуется — требования к Python-компоненту `tasklerq-ha` не меняются, а REST API v1 остаётся полностью обратно совместимым.)*

## Impact

- Миграции БД: `migrations/0030_saved_views.sql` (строго аддитивная, совместима с откатом на `v0.3.2`).
- Домен и валидация: `src/domain/search.rs` (`FilterSpec`, `DuePreset`, `SearchSort`, `SearchCursor`, `SavedView`, `SavedViewScope`, `AssigneeFilter`, `BuiltInPreset`, `MAX_QUERY = 200`), `src/domain/validation.rs` (повторное использование `normalize_tags`/`normalize_text`), `src/domain/events.rs` (`start_of_day` с `pub(crate)`).
- Хранилище: `src/storage/repositories/mod.rs`, `src/storage/repositories/items/mod.rs`, `src/storage/repositories/items/find.rs` (`QueryBuilder`, `search`, `list_filtered_page`, явный `now: DateTime<Utc>`), новый `src/storage/repositories/saved_views.rs`, обновление `src/storage/repositories/members.rs` (`detach`), `src/admin/mod.rs` (`Export.saved_views`).
- HTTP API: `src/http/router.rs` (инъекция тестовых часов в `AppState`), `src/http/api/mod.rs` (регистрация маршрутов `/views*` и вынос `ApiJson` из `src/http/api/capture/mod.rs`), `src/http/api/search.rs` (`RawQuery` + `url::form_urlencoded`), новый `src/http/api/views.rs`, `src/http/api/dto.rs`.
- Telegram UI: `src/telegram/bot/model.rs`, `src/telegram/bot/screens.rs`, `src/telegram/bot/card.rs`, `src/telegram/bot/forms/mod.rs` (`MAX_QUERY = 200`), `src/telegram/bot/forms/actions.rs`, `src/telegram/bot/forms/view.rs`, `src/telegram/bot/forms/editor.rs`, `src/telegram/bot/routing.rs`, `src/telegram/bot/mod.rs`, новый `src/telegram/bot/views.rs`, `src/telegram/ru.rs`.
- Тесты: `tests/integration/main.rs` (регистрация `mod saved_views;` и `mod telegram_views;`), `tests/integration/search.rs`, `tests/integration/migrations.rs`, новые интеграционные модули `tests/integration/saved_views.rs` и `tests/integration/telegram_views.rs`, unit-тесты `FilterSpec`/`SearchCursor`/`TextRoute`.
- Документация: `docs/ha-api.md`, `docs/telegram-ux.md`, `docs/domain-model.md`.
