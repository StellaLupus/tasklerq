# Proposal

## Why

В Tasklerq список покупок (`ListKind::Shopping`) сейчас отображается плоским перечнем в порядке добавления (`position`), без разделения по отделам и без учёта расположения отделов в разных магазинах. Когда в списке 15–30 позиций, приходится постоянно прокручивать список туда-обратно в магазине. Категории покупок, память автокатегоризации household и профили магазинов закрывают третий трек `v0.4` (`docs/roadmap.md`) без хардкода словаря в коде и без изменения контракта LLM `capture-v4` / `Capture-0.8B` (поддержка LLM-раскладки по отделам `capture-v5` выносится в отдельный следующий change поверх готовой базы `0026`).

## What Changes

**Модель данных и строго аддитивная миграция `0032_shopping_categories.sql`**
- Добавляются таблицы на уровне household:
  - `shopping_categories` (`id`, `household_id`, `name`, `position`, `created_at`, `updated_at`; лимит `MAX_SHOPPING_CATEGORIES = 50`, регистронезависимая уникальность `lower(name)` по household, имя 1–64 символа; без `builtin_key`);
  - `shopping_stores` (`id`, `household_id`, `name`, `created_at`, `updated_at`; лимит `MAX_SHOPPING_STORES = 20`, регистронезависимая уникальность `lower(name)` по household, имя 1–64 символа);
  - `shopping_store_categories` (`store_id`, `category_id`, `household_id`, `position` — порядок отделов для конкретного магазина);
  - `shopping_category_memory` (`household_id`, `normalized_title`, `category_id`, `updated_at` — лимит `MAX_CATEGORY_MEMORY = 2000` на household с вытеснением самых старых по `updated_at`).
- В `items` добавляется аддитивная nullable-колонка `category_id UUID` с составным FK `(category_id, household_id) -> shopping_categories (id, household_id) ON DELETE SET NULL (category_id)` (совместимо с PostgreSQL 15+ и безопасно для отката на схемы `0001..0031`, т.к. все запросы используют явный `ITEM_COLUMNS` без `SELECT *`).
- Миграция выполняет бэкфил 11 стартовых редактируемых русских отделов («Овощи и фрукты», «Молочное и яйца», «Мясо и рыба», «Хлеб и выпечка», «Бакалея и крупы», «Заморозка», «Напитки», «Сладости и снеки», «Бытовая химия и дом», «Гигиена и уход», «Аптека») для существующих активных household (`deleted_at IS NULL`, `gen_random_uuid()`, `ON CONFLICT DO NOTHING`) как обычные редактируемые строки; те же 11 отделов создаются в `households::insert_household` и `storage::seed`.
- При удалении категории репозиторий сначала блокирует строку категории `FOR UPDATE`, затем явно выполняет `UPDATE items SET category_id = NULL, updated_at = $now WHERE household_id = $1 AND category_id = $2 AND deleted_at IS NULL` (без инкремента `version`) до `DELETE`, чтобы инкрементальный снапшот Home Assistant (`updated_at > since`) гарантированно получил очистку `category_id`.

**Домен, разделение `Shopping`/`Checklist` и память автокатегоризации household**
- Категории и сортировка по магазинам применяются строго к `ListKind::Shopping` (`ListKind::Checklist`, `Tasks`, `Events` отклоняют непустой `category_id` с `422` в `validate_fields_for_kind`; `Shopping` и `Checklist` разделяются в `shopping.rs`, `card.rs`, `forms/mod.rs::lists_of_kind`, `forms/editor.rs::switch_list`, `forms/view.rs`, `model.rs::to_new_item`).
- В `src/domain/shopping.rs` вводится единая нормализация названия `normalize_shopping_title(raw) -> Option<String>` (`trim` + `ё -> е` + `to_lowercase` + снятие краевой пунктуации + схлопывание пробелов; пустой результат или длина `> 200` возвращают `None` и пропускают операции с памятью без ошибки БД). Встроенного статического RU-словаря в коде нет.
- Автокатегоризация выполняется внутри `items::create` (покрывая все 6 боевых путей: редактор, прямое добавление, дубликат «добавить отдельно», прямой LLM-разбор на экране покупок, подтверждение/auto черновика, REST API/HA):
  - `category_id = Field::Value(id)` → проверка принадлежности household + сохранение правила в `shopping_category_memory`;
  - `category_id = Field::Null` → явное `NULL` без автокатегоризации;
  - `category_id = Field::Missing` → поиск в `shopping_category_memory` по `norm(title)`, при промахе `NULL` («Без категории»).
- При явной смене `category_id` в `items::update` (`Field::Value(id)`) правило в `shopping_category_memory` обновляется; при явном снятии (`Field::Null`) правило для `norm(title)` удаляется, чтобы отдел больше не подставлялся автоматически; правка опечатки в `title` без `patch.category_id` категорию не перезаписывает.
- Для `Field<T>` (`src/domain/models.rs`, где `is_missing()` уже реализован) добавляется ручной `Serialize` для безопасного JSON round-trip `ItemDraft.category_id` и `RawItem.category_id` (`#[serde(default, skip_serializing_if = "Field::is_missing")]`). `RawItem.category_id` — внутреннее поле черновика (как `assignee_id`), сохраняющее выбор отдела из редактора `EditorTarget::DraftItem` без изменения wire-контракта `capture-v4`.
- В `Item` и `ItemSnapshot` поле `category_id: Option<Uuid>` получает `#[serde(default)]` (совместимость со старыми снимками `item_events.payload["before"]`), а `restore_from_snapshot` мягко деградирует удалённую категорию в `None` (не откатывая `shopping_category_memory`).

**Telegram UI: группировка, магазины и управление (`SHOPPING_PAGE_SIZE = 16`)**
- Личный режим отображения списка покупок хранится в `users.settings["shopping"]` (`{ "list_modes": { "<list_id>": { "mode": "default" | "category" | "store", "store_id"?: "<uuid>" } } }`, обновляется под `FOR UPDATE`, без изменения структуры `Screen::List`/`Action`), по умолчанию **`category` («По отделам»)**. При удалении выбранного магазина режим мягко деградирует в `category`.
- На экране `ListKind::Shopping` открытые позиции группируются по отделам (`ui.bold("<Отдел>")`), секция «Без категории» идёт в конце «Купить», а «Куплено» остаётся плоским списком внизу; размер страницы для `ListKind::Shopping` увеличен до **`16` позиций** (`SHOPPING_PAGE_SIZE = 16`, для `Checklist` и задач остаётся `PAGE_SIZE = 8`).
- Над футером списка покупок (в т.ч. на пустом списке) добавляется отдельный компактный ряд переключения режима (`[🗂 По отделам]` / `[🏪 <Магазин>]` / `[↕ По порядку]`), открывающий выбор режима/магазина и переход к управлению отделами и магазинами. То же управление дублируется в `⚙️ Настройки` → `[🛒 Магазины и отделы]` (`src/telegram/bot/settings.rs`).
- Любой активный участник household (`owner` и `member`) может создавать, переименовывать, удалять и менять порядок отделов и магазинов (порядок в Telegram настраивается кнопками `⬆️ Выше` / `⬇️ Ниже`; формы создания/переименования работают через `Form::ShoppingText` с вложенным `SAVEPOINT` при проверке дубликатов и inline-ошибками; на экране `Screen::ShoppingStoreOrder` свободный текст блокируется баннером).
- На карточке покупки (`Screen::Item` для открытой позиции `ListKind::Shopping`) добавляется кнопка `[🗂 Категория]` и строка текущего отдела (строка отдела отображается и на выполненной карточке без кнопки смены), а в едином редакторе (`editor.rs`) — пагинированный шаг `Step::Category` с полным участием в conflict-merge, `unchanged` и `EditorTarget::DraftItem`.

**REST API v1 и `admin::export`**
- По единым конвенциям `0024`/`0025` (`AuthContext`+`require_read` / `WriteAuth` до разбора тела, `ApiJson`, `Path<String>` + `parse_uuid`, `RawQuery`, `state.now()`) добавляются и обновляются:
  - `GET/POST /api/v1/shopping/categories`, `PATCH/DELETE /api/v1/shopping/categories/{id}`, `PUT /api/v1/shopping/categories/order`;
  - `GET/POST /api/v1/shopping/stores`, `PATCH/DELETE /api/v1/shopping/stores/{id}`, `PUT /api/v1/shopping/stores/{id}/order`;
  - перевод `GET/POST /api/v1/lists/{id}/items` и `PATCH /api/v1/items/{id}` в `src/http/api/items.rs` на `WriteAuth`/`ApiJson` (без `deny_unknown_fields` на существующих DTO)/`Path<String>`+`parse_uuid`/`state.now()` с добавлением `?sort=default|category|store` и `?store_id=<uuid>` в `GET /api/v1/lists/{id}/items` (`422` для не-`Shopping`, `404` для чужого/несуществующего `store_id`) и `category_id` (`Field<Uuid>`) в `CreateItemRequest` и `ItemPatch` (в `UpdateItemRequest` попадает через `#[serde(flatten)]`).
- В `admin::export` (`tasklerq admin export` и выгрузка в консоли) добавляются массивы `shopping_categories`, `shopping_stores` (с порядками отделов) и `shopping_category_memory` (а `users.settings["shopping"]` уже попадает в `ExportMember.settings`).

## Non-goals

- Встроенный статический RU-словарь продуктов и колонка `builtin_key` в коде/БД.
- LLM-автокатегоризация неизвестных позиций (`capture-v5`, передача отделов в `CaptureContext`, переобучение `Capture-0.8B` — вынесено в отдельный следующий change с приоритетом «память household → LLM → `None`»).
- Категории и магазины для `ListKind::Checklist`, `Tasks` и `Events`.
- Режим «Пройти маршрут» (tap-to-order) в Telegram и привязка `default_store_id` на уровне `lists`.
- Изменения Python-кода `tasklerq-ha`, фильтр `category_id` в `FilterSpec` / `GET /api/v1/search` (`0024`) и массовая смена категории в `POST /api/v1/items/bulk` (`0025`).
- Цены, чеки, штрихкоды, бюджеты, рецепты (`docs/roadmap.md` → Later), импорт JSON, гибкие напоминания (`0027`).
- Пользовательский веб-/мобильный UI, CalDAV, групповые чаты, SaaS и HA add-on.

## Capabilities

### New Capabilities

<!-- Новых capability не вводится: требования распределены по существующим доменным спецификациям. -->

### Modified Capabilities

- `shopping-lists`: новые требования «Категории покупок и автокатегоризация», «Магазины и сортировка списка покупок» и «REST API категорий и магазинов покупок».
- `telegram-rich-ui`: обновление «Маршрутизация текста по экрану» (формы создания/переименования категории и магазина и блокировка текста на экране перестановки отделов магазина), обновление «Экран настроек» (кнопка «🛒 Магазины и отделы») и новые требования «Группировка и сортировка списка покупок» и «Управление категориями и магазинами в Telegram».
- `admin-console`: обновление «Выгрузка household в консоли» (включение `shopping_categories`, `shopping_stores` и `shopping_category_memory` в JSON-выгрузку).

*(Примечание: для `task-management`, `identity-sharing`, `llm-capture` и `home-assistant-bridge` дельта-спеки не требуются — `Item.category_id` обратно совместим с `tasklerq-ha` и историческими снимками `item_events`, wire-контракт `capture-v4` не меняется, а правила членства прежние.)*

## Impact

- Миграции БД: `migrations/0032_shopping_categories.sql` (строго аддитивная, PG 15+, совместима с откатом на схемы `0001..0031`).
- Домен и валидация: новый `src/domain/shopping.rs` (`DEFAULT_SHOPPING_CATEGORIES`, `normalize_shopping_title`, `ShoppingCategory`, `ShoppingStore`, `ShoppingSortMode`, `ShoppingUserSettings`, `CategoryMemoryEntry`), `src/domain/mod.rs`, `src/domain/models.rs` (`impl Serialize for Field<T>`, `Item.category_id`, `ItemPatch.category_id`, `NewItem.category_id`), `src/domain/validation.rs` (`ValidatedItem.category_id`, `validate_fields_for_kind`).
- Черновики capture (только внутреннее поле, без смены wire-формата `capture-v4`): `src/capture/schema.rs` (`RawItem.category_id`), `src/capture/convert.rs`, `src/capture/validate.rs`, `src/capture/draft.rs`, `src/http/api/capture/mod.rs`, `src/telegram/bot/capture/mod.rs`.
- Хранилище: новый `src/storage/repositories/shopping.rs`, `src/storage/repositories/mod.rs`, `src/storage/repositories/households.rs` (вставка 11 стартовых отделов), `src/storage/seed.rs`, `src/storage/repositories/users.rs` (`set_shopping_mode` под `FOR UPDATE`), `src/storage/repositories/items/{row,read,write,lifecycle}.rs`, `src/admin/mod.rs` (`Export`).
- HTTP API: новый `src/http/api/shopping.rs`, `src/http/api/mod.rs`, `src/http/api/items.rs`, `src/http/api/dto.rs`.
- Telegram UI: новый `src/telegram/bot/shopping_manage.rs`, `src/telegram/bot/shopping.rs`, `src/telegram/bot/card.rs`, `src/telegram/bot/settings.rs`, `src/telegram/bot/screens.rs`, `src/telegram/bot/model.rs`, `src/telegram/bot/forms/{mod,actions,view,state,editor}.rs`, `src/telegram/bot/routing.rs`, `src/telegram/bot/mod.rs`, `src/telegram/ru.rs`.
- Тесты: `tests/integration/main.rs` (`mod shopping_categories;`, `mod telegram_shopping_categories;`), `tests/integration/migrations.rs` (`copy_migrations_through(31, &dir)`), новые `tests/integration/shopping_categories.rs` и `tests/integration/telegram_shopping_categories.rs`, проверка/обновление затронутых тестов в `tests/integration/{telegram_screens,telegram_flow,api,seed}.rs`, unit-тесты нормализации, `Field<T>`/`ItemDraft` round-trip и `TextRoute`.
- Документация: `docs/ha-api.md`, `docs/telegram-ux.md`, `docs/domain-model.md`.
