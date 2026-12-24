# Design

## Context

Текущее устройство списков покупок в Tasklerq:
- Все 6 боевых путей создания позиций сходятся в [`items::create`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/write.rs#L32) (`editor.rs`, `additions.rs`, `shopping.rs`, `capture_worker.rs:707`, `capture/draft.rs:1093`, `http/api/items.rs:96`); отдельный прямой SQL используется в [`src/storage/seed.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/seed.rs).
- `ListKind::Shopping` и `ListKind::Checklist` сейчас объединены в нескольких местах: [`src/telegram/bot/screens.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/screens.rs#L491-L495) направляет все не-`Tasks` списки в `shopping::list_view`; [`src/telegram/bot/card.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/card.rs), [`src/telegram/bot/forms/editor.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/forms/editor.rs), [`src/telegram/bot/forms/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/forms/mod.rs#L450-L463) (`lists_of_kind`), [`src/telegram/bot/forms/view.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/forms/view.rs#L153) и [`src/telegram/bot/model.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/model.rs#L1819) (`ItemDraft::to_new_item`) используют общую ветку `!matches!(kind, ListKind::Tasks | ListKind::Events)`.
- Инкрементальный снапшот HA ([`items::snapshot`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/read.rs#L120)) отбирает изменения по `i.updated_at > $since`, поэтому каскадный `ON DELETE SET NULL` без блокировки строки категории и явного `UPDATE items SET category_id = NULL, updated_at = $now` оставит у клиентов HA устаревший `category_id`.
- `ItemResponse` ([`src/http/api/dto.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/dto.rs#L32)) и `ExportItem` ([`src/admin/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/admin/mod.rs#L603)) используют `#[serde(flatten)] pub item: Item`; `UpdateItemRequest` ([`src/http/api/dto.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/dto.rs#L115-L127)) уже содержит `#[serde(flatten)] pub patch: ItemPatch`.
- `Field<T>` ([`src/domain/models.rs`](file:///home/stellalupus/work_home/tasklerq/src/domain/models.rs#L485-L522)) сейчас реализует только `Deserialize` (метод `is_missing()` уже есть на строке 498), но не `Serialize`, тогда как `ItemDraft` (`Form::Editor` в `conversation_states.data`) и `RawItem` (`capture_drafts.parsed`) требуют `Serialize + Deserialize` с сохранением различия между `Missing` и `Null`.
- Во всех запросах к `items` используется явный `ITEM_COLUMNS` (нет `SELECT *`), поэтому добавление nullable-колонки `items.category_id` безопасно для отката на образы со схемами `0001..0031` (`MIGRATOR.set_ignore_missing(true)`).
- В `users::update_profile` ([`src/storage/repositories/users.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/users.rs#L200)) JSONB `users.settings` обновляется под `FOR UPDATE` с сохранением остальных ключей (`settings["notifications"]`) и возвратом обновлённого `User`.
- По замерам RichMessage на живом боте ([`docs/telegram-ux.md`](file:///home/stellalupus/work_home/tasklerq/docs/telegram-ux.md#L2347-L2354)), HTML-разметка не входит в лимит длины (прошёл HTML 45 000 символов при 10 000 видимого текста; лимиты — до 500 блоков, 400 кнопок, ~17 490 видимых кириллических символов до молчаливой обрезки), а не стандартные 4096 символов HTML Bot API.

## Goals / Non-Goals

**Goals:**
- Ввести настраиваемые категории household (`shopping_categories`), профили магазинов (`shopping_stores` + `shopping_store_categories`) и память автокатегоризации (`shopping_category_memory`) строго для `ListKind::Shopping`.
- Предзаполнить 11 обычных редактируемых стартовых отделов для новых и существующих активных household, а автокатегоризацию выполнять через серверную память household (`shopping_category_memory`) внутри `items::create` без хардкода словаря в коде и без изменения wire-контракта `capture-v4` / `Capture-0.8B`.
- Поддержать группировку и сортировку списка покупок в Telegram (`SHOPPING_PAGE_SIZE = 16`, личный режим в `users.settings["shopping"]`, дефолт «По отделам», «Без категории» в конце «Купить», «Куплено» плоским списком, управление с `⬆️/⬇️`, `[🗂 Категория]` на карточке, пагинированный `Step::Category` в редакторе, включая `EditorTarget::DraftItem` через внутреннее поле `RawItem.category_id`).
- Предоставить REST API `/api/v1/shopping/*`, выровнять `items::{list,create,update}` в `src/http/api/items.rs` на конвенции `0024`/`0025` (`WriteAuth`/`ApiJson`/`Path<String>`+`parse_uuid`/`state.now()`), добавить сортировку `GET /api/v1/lists/{id}/items`, `category_id` в `POST`/`PATCH` элементов и экспорт в `admin::export`.

**Non-Goals:**
- Встроенный статический RU-словарь продуктов и колонка `builtin_key`.
- LLM-автокатегоризация неизвестных позиций (`capture-v5` + дообучение `Capture-0.8B` — отдельный следующий change, который ляжет поверх `RawItem.category_id` и `shopping_category_memory` с приоритетом «память → LLM → `None`»).
- Категории для `Checklist`/`Tasks`/`Events`, tap-to-order «Пройти маршрут», `default_store_id` на `lists`.
- Изменения `tasklerq-ha`, `FilterSpec` (`0024`), `bulk` (`0025`), цены, чеки, рецепты, импорт JSON, гибкие напоминания (`0027`).

## Decisions

### 1. Схема БД и миграция `0032_shopping_categories.sql`

```sql
CREATE TABLE shopping_categories (
    id           UUID PRIMARY KEY,
    household_id UUID NOT NULL REFERENCES households(id) ON DELETE CASCADE,
    name         TEXT NOT NULL CHECK (char_length(btrim(name)) BETWEEN 1 AND 64),
    position     INTEGER NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT shopping_categories_id_household_uq UNIQUE (id, household_id)
);

CREATE UNIQUE INDEX shopping_categories_household_name_uq
    ON shopping_categories (household_id, lower(name));

CREATE INDEX shopping_categories_household_pos_idx
    ON shopping_categories (household_id, position, id);

CREATE TABLE shopping_stores (
    id           UUID PRIMARY KEY,
    household_id UUID NOT NULL REFERENCES households(id) ON DELETE CASCADE,
    name         TEXT NOT NULL CHECK (char_length(btrim(name)) BETWEEN 1 AND 64),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT shopping_stores_id_household_uq UNIQUE (id, household_id)
);

CREATE UNIQUE INDEX shopping_stores_household_name_uq
    ON shopping_stores (household_id, lower(name));

CREATE TABLE shopping_store_categories (
    store_id     UUID NOT NULL,
    category_id  UUID NOT NULL,
    household_id UUID NOT NULL,
    position     INTEGER NOT NULL,
    PRIMARY KEY (store_id, category_id),
    CONSTRAINT shopping_store_categories_store_fk
        FOREIGN KEY (store_id, household_id)
        REFERENCES shopping_stores (id, household_id)
        ON DELETE CASCADE,
    CONSTRAINT shopping_store_categories_category_fk
        FOREIGN KEY (category_id, household_id)
        REFERENCES shopping_categories (id, household_id)
        ON DELETE CASCADE
);

CREATE INDEX shopping_store_categories_order_idx
    ON shopping_store_categories (store_id, position, category_id);

CREATE TABLE shopping_category_memory (
    household_id     UUID NOT NULL REFERENCES households(id) ON DELETE CASCADE,
    normalized_title TEXT NOT NULL CHECK (char_length(btrim(normalized_title)) BETWEEN 1 AND 200),
    category_id      UUID NOT NULL,
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (household_id, normalized_title),
    CONSTRAINT shopping_category_memory_cat_fk
        FOREIGN KEY (category_id, household_id)
        REFERENCES shopping_categories (id, household_id)
        ON DELETE CASCADE
);

CREATE INDEX shopping_category_memory_updated_idx
    ON shopping_category_memory (household_id, updated_at, normalized_title);

ALTER TABLE items ADD COLUMN category_id UUID;

ALTER TABLE items
    ADD CONSTRAINT items_category_household_fk
    FOREIGN KEY (category_id, household_id)
    REFERENCES shopping_categories (id, household_id)
    ON DELETE SET NULL (category_id);

CREATE INDEX items_shopping_category_idx
    ON items (household_id, list_id, category_id)
    WHERE deleted_at IS NULL;
```

**Гарантии БД, конкурентность и миграция:**
- **Строго аддитивна (PostgreSQL 15+):** `ON DELETE SET NULL (category_id)` (PG 15+) обнуляет только `category_id`, оставляя `household_id NOT NULL` нетронутым; составные FK запрещают меж-household ссылки на уровне БД. Для генерации UUID в SQL-бэкфиле `0032` используется строго **`gen_random_uuid()`** (PG 13+; не `uuidv7()`, чтобы не ломать PostgreSQL 15–17; в Rust-коде для новых записей используется `Uuid::now_v7()`).
- **Бэкфил в `0032` и `seed.rs`:** для каждого активного household (`SELECT id FROM households WHERE deleted_at IS NULL`) вставляются 11 стартовых отделов (`position = 0..10`) с `ON CONFLICT DO NOTHING` (без целевой колонки, чтобы быть идемпотентным по `shopping_categories_household_name_uq`). Те же 11 отделов вставляются через `shopping::seed_default_categories` (`ON CONFLICT DO NOTHING`) в [`households::insert_household`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/households.rs) и в [`src/storage/seed.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/seed.rs). В `seed.rs` при первичной вставке существующих демо-покупок («Молоко», «Хлеб», «Яйца» — не меняя их `title`, с `ON CONFLICT (id) DO NOTHING`) проставляются `category_id` по именам стартовых отделов («Молочное и яйца» / «Хлеб и выпечка»), не перезаписывая существующие строки при повторном запуске `seed::run` (`tests/integration/seed.rs`).
- **Удаление категории и HA-снапшот (без гонок):** в одной транзакции:
  1. `SELECT id FROM shopping_categories WHERE id = $1 AND household_id = $2 FOR UPDATE` — при отсутствии возвращает `DomainError::NotFound`; блокировка `FOR UPDATE` предотвращает конкурентные `items::create`/`items::update` (которым нужен неявный `FOR KEY SHARE` по FK), исключая обнуление `category_id` без продвижения `updated_at`.
  2. `UPDATE items SET category_id = NULL, updated_at = $3 WHERE household_id = $1 AND category_id = $2 AND deleted_at IS NULL` (`version` намеренно **не** инкрементируется, чтобы не ломать открытые редакторы `409 Conflict`, но `updated_at` продвигается для `items::snapshot`).
  3. `DELETE FROM shopping_categories WHERE id = $1 AND household_id = $2`. Для мягко удалённых строк и каскадного удаления household страхует FK `ON DELETE SET NULL (category_id)`.
- **Лимиты, сериализация и вложенный `SAVEPOINT` при `23505`:**
  - `MAX_SHOPPING_CATEGORIES = 50`, `MAX_SHOPPING_STORES = 20`, `MAX_CATEGORY_MEMORY = 2000`.
  - В `create_category`, `create_store`, `reorder_categories` берётся `SELECT id FROM households WHERE id = $1 FOR NO KEY UPDATE` (сериализует лимиты `50`/`20` и проверку полного набора ID в `reorder_categories`; `reorder_categories` также обновляет `shopping_categories.updated_at = $now`).
  - В `set_store_order` и `move_category_in_store` берётся `SELECT id FROM shopping_stores WHERE id = $1 AND household_id = $2 FOR UPDATE` (и обновляется `shopping_stores.updated_at = $now`), исключая потерю сдвигов и гонку с `DELETE` магазина.
  - В `create_category`, `rename_category`, `create_store`, `rename_store` сам запрос `INSERT`/`UPDATE` выполняется внутри вложенного `SAVEPOINT` (с `ROLLBACK TO SAVEPOINT` при `SQLSTATE 23505` → `DomainError::Conflict` и `RELEASE SAVEPOINT` при успехе), чтобы перехват дубликата имени внутри Telegram-транзакции (`SAVEPOINT bot_step`) никогда не переводил транзакцию PostgreSQL в состояние `25P02 (current transaction is aborted)`.
  - Имена нормализуются через `validation::normalize_text(name, 64, ...)`. При вставке в `shopping_category_memory` сверх 2000 удаляются самые старые по `(updated_at ASC, normalized_title ASC)` записи этого household.

### 2. Домен (`src/domain/shopping.rs`), `Field<T>` и память автокатегоризации

**11 стартовых редактируемых отделов (`DEFAULT_SHOPPING_CATEGORIES`, `position = 0..10`):**
1. `Овощи и фрукты`
2. `Молочное и яйца`
3. `Мясо и рыба`
4. `Хлеб и выпечка`
5. `Бакалея и крупы`
6. `Заморозка`
7. `Напитки`
8. `Сладости и снеки`
9. `Бытовая химия и дом`
10. `Гигиена и уход`
11. `Аптека`

Это обычные строки в `shopping_categories` без `builtin_key` и без хардкода-словаря в Rust-коде: семья может переименовать, удалить или добавить любые отделы.

**Нормализация ключа памяти (`src/domain/shopping.rs`):**
- `normalize_shopping_title(raw: &str) -> Option<String>`: `trim`, замена `ё`/`Ё` → `е`, `to_lowercase`, снятие краевой пунктуации, схлопывание подряд идущих пробелов.
- Если результат пустой (например, названия из пунктуации `"..."`, `"---"`, `"???"`) или его длина `chars().count() > MAX_TITLE` (`200`, например, при расширении Unicode-символов вроде 200×`'İ'` → 400 символов в `.to_lowercase()`), возвращается `None`. В этом случае `items.category_id` сохраняется штатно, а все операции с `shopping_category_memory` (`lookup_memory`, `remember_category`, `forget_memory`) пропускаются как no-op — нарушение `CHECK (char_length(btrim(normalized_title)) BETWEEN 1 AND 200)` (`23514`) невозможно.

**Сериализация `Field<T>` (`src/domain/models.rs`) и `RawItem.category_id` (`src/capture/schema.rs`):**
- Для `Field<T>` (где `pub fn is_missing(&self) -> bool` уже реализован) добавляется ручная реализация `impl<T: Serialize> Serialize for Field<T>`: `Field::Value(v)` сериализуется как `v`, а `Field::Null | Field::Missing` — как `null`.
- Поля `ItemDraft.category_id: Field<Uuid>` и `RawItem.category_id: Field<Uuid>` аннотируются `#[serde(default, skip_serializing_if = "Field::is_missing")]`:
  - `Missing` опускается в JSON и при десериализации возвращается как `Field::Missing` (автокатегоризация по памяти при создании остаётся включённой и после промежуточных шагов редактора, а старые открытые черновики десериализуются без ошибки);
  - `Null` сериализуется как `"category_id": null` и возвращается как `Field::Null`;
  - `Value(id)` сериализуется как `"category_id": "<uuid>"` и возвращается как `Field::Value(id)`.
- `ItemDraft::default()` задаёт `category_id: Field::Missing` (для `EditorTarget::New`); `ItemDraft::from_snapshot` задаёт `Some(id) => Field::Value(id)`, `None => Field::Null` (для `EditorTarget::Item`).
- `RawItem.category_id` (`src/capture/schema.rs`) — строго внутреннее поле черновика (как уже существующее `assignee_id` на строке 133), оно **не** включается в LLM wire-контракт `capture-v4` (`src/capture/wire.rs`, `prompt.rs`, `contract.rs`), инициализируется `Field::Missing` в `src/capture/convert.rs` и `src/http/api/capture/mod.rs`, сохраняет выбор отдела при редактировании `EditorTarget::DraftItem` (`src/telegram/bot/capture/mod.rs`) и передаётся в `NewItem` при подтверждении черновика (`src/capture/draft.rs`, `src/capture/validate.rs:360`). В `draft::apply` смена `target_kind` с `Shopping` на другой вид сбрасывает `raw.category_id = Field::Missing`; при подтверждении черновика, если выбранная в `RawItem.category_id` категория была удалена до подтверждения, она мягко деградирует в `Field::Missing` (чтобы подтверждение черновика не падало с `422`).

**Жизненный цикл `category_id` в `items`:**
- `NewItem` / `ValidatedItem` ([`src/domain/models.rs`](file:///home/stellalupus/work_home/tasklerq/src/domain/models.rs#L441), [`src/domain/validation.rs`](file:///home/stellalupus/work_home/tasklerq/src/domain/validation.rs#L28)): добавляется `pub category_id: Field<Uuid>` (без `#[serde(default)]`, т.к. эти структуры не используют serde). В `validate_fields_for_kind`: если `list_kind != ListKind::Shopping` и `matches!(category_id, Field::Value(_))` → `DomainError::Validation("category_id is only allowed for shopping lists")` (`422`).
- В `items::create` ([`src/storage/repositories/items/write.rs`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/write.rs)):
  - Для `list.kind != ListKind::Shopping`: `category_id = None` (`Field::Value(_)` уже отклонено в `validate_fields_for_kind`).
  - Для `list.kind == ListKind::Shopping`:
    - `Field::Value(cat_id)` → проверяется существование `(cat_id, household_id)` через `SELECT id FROM shopping_categories WHERE id = $1 AND household_id = $2 FOR KEY SHARE` (иначе `DomainError::Validation` `422`; `FOR KEY SHARE` исключает окно гонки `23503` с конкурентным `delete`), сохраняется `Some(cat_id)` и вызывается `remember_category` (если `normalize_shopping_title` вернул `Some(norm)`).
    - `Field::Null` → сохраняется `None` без автокатегоризации и без изменения памяти.
    - `Field::Missing` → `lookup_memory` по `normalize_shopping_title(&title)` (при промахе или `None` → `None`, «Без категории»).
- В `items::update` / `ItemPatch`: добавляется `#[serde(default)] pub category_id: Field<Uuid>`:
  - Для `list.kind != ListKind::Shopping`: `Field::Value(_)` → `DomainError::Validation` (`422`); `Field::Null` на не-`Shopping` с уже `None` — no-op.
  - Для `list.kind == ListKind::Shopping`:
    - `Field::Value(cat_id)` → проверяется принадлежность household через `SELECT ... FOR KEY SHARE` (`422` иначе), обновляется `items.category_id`, вызывается `remember_category` для `norm(final_title)` (включая обновление `updated_at` памяти при повторной передаче того же `cat_id`).
    - `Field::Null` → `items.category_id = NULL` и вызывается `forget_memory` для `norm(final_title)` (чтобы явное снятие категории удаляло правило памяти, даже если у данной позиции `category_id` уже `None`).
    - `Field::Missing` → `category_id` не меняется (правка опечатки в `title` не перезаписывает выбранный отдел).
  - Порядок в `items::update`: `remember_category` / `forget_memory` выполняются **строго после** всех проверок (`row.version == version`, `ensure_assignee`, `ensure_category`, `validate_fields_for_kind` — отказ `409`/`422` не меняет память household), но **до** раннего выхода `unchanged`. Само `unchanged` учитывает изменение `items.category_id` (при no-op `items` не инкрементирует `version`).
- Совместимость снимков и `undo`:
  - `Item.category_id: Option<Uuid>` и `ItemSnapshot.category_id: Option<Uuid>` аннотируются `#[serde(default)]`.
  - `lifecycle::restore_from_snapshot` проверяет существование `before.category_id` в `shopping_categories` (если категория была удалена — восстанавливает `None`, не падая по FK). `items::undo_last` / `restore_from_snapshot` восстанавливает только `items.category_id` и намеренно не откатывает `shopping_category_memory`. `lifecycle::restore_snapshot` (`reopen` позиции из «Куплено») не затирает `category_id`.

### 3. Сортировка списка покупок и личные настройки `users.settings["shopping"]`

В `src/domain/shopping.rs` определяются:
- `ShoppingSortMode`: `Default` (`"default"`, по `position, created_at, id`) | `Category` (`"category"`, по `shopping_categories.position`) | `Store(Uuid)` (`"store"`, по `shopping_store_categories.position`, затем fallback на `shopping_categories.position`).
- `ShoppingUserSettings` в `users.settings["shopping"]`: `{ "list_modes": { "<list_id>": { "mode": "default" | "category" | "store", "store_id"?: "<uuid>" } } }` (отсутствующая запись для `list_id` трактуется как `ShoppingSortMode::Category`; невалидный/удалённый `store_id` при чтении мягко деградирует в `ShoppingSortMode::Category` без ошибки).
- В `src/storage/repositories/users.rs` добавляется `users::set_shopping_mode(conn, household_id, user_id, list_id, mode, now) -> Result<User, DomainError>` под `SELECT ... FROM users ... FOR UPDATE`, изменяющая только ключ `settings["shopping"]` без затрагивания `settings["notifications"]` и возвращающая обновлённого `User` (чтобы обработчик Telegram сразу обновил `ctx.user = Some(user)` до отрисовки `Screen::List`).
- **Единое правило сортировки открытых позиций (`ListKind::Shopping`):**
  - `Default`: `status = 'open'` сверху, затем `i.position ASC, i.created_at ASC, i.id ASC`.
  - `Category`: `status = 'open'` сверху; среди открытых: `(i.category_id IS NULL) ASC` (категоризированные выше, «Без категории» в конце «Купить`), `c.position ASC NULLS LAST, c.id ASC NULLS LAST, i.position ASC, i.created_at ASC, i.id ASC`; среди выполненных («Куплено»): `i.position ASC, i.created_at ASC, i.id ASC` (плоский список).
  - `Store(store_id)`: `status = 'open'` сверху; среди открытых: `(i.category_id IS NULL) ASC`, `(sc.position IS NULL) ASC` (настроенные отделы магазина первыми, новые/ненастроенные отделы после них), `sc.position ASC NULLS LAST, c.position ASC NULLS LAST, c.id ASC NULLS LAST, i.position ASC, i.created_at ASC, i.id ASC`; среди выполненных: плоский список.

### 4. REST API v1 (`src/http/api/shopping.rs`, `items.rs`, `mod.rs`) и `admin::export`

Все новые маршруты `/api/v1/shopping/*` регистрируются в `api::router` ([`src/http/api/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/http/api/mod.rs)) и используют `AuthContext` + `require_read` (до разбора параметров) / `WriteAuth` (`403` до чтения тела), `ApiJson<T>` (`#[serde(deny_unknown_fields)]` на новых DTO), `Path<String>` + `parse_uuid` (`422` JSON) и `state.now()`:
- `GET /api/v1/shopping/categories` (`ha:read`) → `{ categories: [{ id, name, position, created_at, updated_at }] }`.
- `POST /api/v1/shopping/categories` (`ha:write`, `{ name }`) → `201` (дубликат/лимит 50 → `409`, пустое/>64 → `422`).
- `PATCH /api/v1/shopping/categories/{id}` (`ha:write`, `{ name }`) → `200` (`404`, дубликат → `409`).
- `DELETE /api/v1/shopping/categories/{id}` (`ha:write`) → `204` (`404`; `FOR UPDATE` + `UPDATE items SET category_id = NULL, updated_at = $now ...` + `DELETE`).
- `PUT /api/v1/shopping/categories/order` (`ha:write`, `{ category_ids: [uuid, ...] }`) → `200`: под `FOR NO KEY UPDATE` на `households` проверяет отсутствие дубликатов и **точный полный набор** всех `id` категорий household (иначе `422`), обновляет `position = 0..n-1` и `updated_at = $now`.
- `GET /api/v1/shopping/stores` (`ha:read`) → `{ stores: [{ id, name, category_ids: [uuid, ...], created_at, updated_at }] }`.
- `POST /api/v1/shopping/stores` (`ha:write`, `{ name }`) → `201` (дубликат/лимит 20 → `409`).
- `PATCH /api/v1/shopping/stores/{id}` (`ha:write`, `{ name }`) → `200` (`404`, дубликат → `409`).
- `DELETE /api/v1/shopping/stores/{id}` (`ha:write`) → `204` (`404`).
- `PUT /api/v1/shopping/stores/{id}/order` (`ha:write`, `{ category_ids: [uuid, ...] }`) → `200`: под `FOR UPDATE` на `shopping_stores` проверяет существование магазина (`404`), отсутствие дубликатов и принадлежность каждого `category_id` текущему household через `SELECT ... FOR KEY SHARE` (`422` иначе; допускается частичный список и пустой массив `category_ids: []` для сброса индивидуального порядка — неперечисленные отделы пойдут после настроенных по `shopping_categories.position`), атомарно заменяет строки в `shopping_store_categories` и обновляет `shopping_stores.updated_at = $now`.
- **Выравнивание `src/http/api/items.rs` (`items::{list,create,update}`):**
  - `GET /api/v1/lists/{id}/items`: переводится на `AuthContext` + `require_read` до разбора параметров, `Path<String>` + `parse_uuid` (`422` JSON) и `RawQuery` для опциональных `sort` (`default` | `category` | `store`, дефолт `default` ради 100% обратной совместимости с `tasklerq-ha`) и `store_id` (`UUID`). Неизвестные ключи игнорируются; дубликаты одиночных ключей, неизвестный `sort`, `sort=store` без `store_id`, `store_id` при `sort != store`, либо `sort != default` для не-`Shopping` списка → `422`; чужой/несуществующий `store_id` → `404`.
  - `POST /api/v1/lists/{id}/items` и `PATCH /api/v1/items/{id}`: переводятся на `WriteAuth` (`403` до разбора тела), `Path<String>` + `parse_uuid` (`422` JSON), `ApiJson<T>` (**без** добавления `#[serde(deny_unknown_fields)]` на существующие `CreateItemRequest`/`UpdateItemRequest` ради совместимости с внешними клиентами) и `state.now()` вместо `chrono::Utc::now()`. Поле `#[serde(default)] pub category_id: Field<Uuid>` добавляется в `CreateItemRequest` и в `ItemPatch` (в `UpdateItemRequest` попадает автоматически через `#[serde(flatten)] pub patch: ItemPatch`, в `ItemResponse` — через `#[serde(flatten)] pub item: Item`).
- **`admin::export` ([`src/admin/mod.rs`](file:///home/stellalupus/work_home/tasklerq/src/admin/mod.rs))**: в `Export` добавляются `shopping_categories: Vec<ExportShoppingCategory>`, `shopping_stores: Vec<ExportShoppingStore>` (включая `category_ids: Vec<Uuid>`) и `shopping_category_memory: Vec<ExportCategoryMemory>`, читаемые в той же `REPEATABLE READ READ ONLY` транзакции.

### 5. Telegram UI (`SHOPPING_PAGE_SIZE = 16`, экраны, редактор и маршрутизация)

- **Разделение `Shopping` и `Checklist`:**
  - Явное разделение `list.kind == ListKind::Shopping` vs `ListKind::Checklist` во всех точках: `screens.rs:491-495`, `shopping.rs`, `card.rs`, `forms/mod.rs:450-463` (`lists_of_kind`), `forms/view.rs:153`, `forms/state.rs`, `forms/editor.rs` и `model.rs:1819` (`ItemDraft::to_new_item` передаёт `category_id` только при `ListKind::Shopping`, иначе `Field::Missing`).
  - `SHOPPING_PAGE_SIZE = 16` применяется только для `ListKind::Shopping`; для `ListKind::Checklist` сохраняется `PAGE_SIZE = 8` и плоский вид без заголовков отделов и без кнопки режима/магазина.
- **Экран `ListKind::Shopping` (`shopping.rs`):**
  - Загружает личный `ShoppingSortMode` из `user.settings["shopping"]` (дефолт `Category`; при удалённом магазине деградирует в `Category`).
  - Получает отсортированные позиции через `items::list_by_list_sorted`, разбивает на страницы по `SHOPPING_PAGE_SIZE = 16`.
  - В режимах `Category` и `Store`: внутри среза страницы перед каждой сменой отдела открытых позиций вставляет `ui.bold(&clip(&cat_name, 32))` (для `None` — `ui.bold("Без категории")`); перед первой выполненной позицией на странице — `ui.bold("Куплено")` (плоским списком без категорий). В режиме `Default` — прежний плоский вид.
  - Над футером действий (и на пустом списке покупок тоже) добавляет отдельный компактный ряд с 1 кнопкой текущего режима: `[🗂 По отделам]` / `[🏪 <clip(store_name, 24)>]` / `[↕ По порядку]` → открывает `Screen::ShoppingMode { list_id, from_lists }`.
- **Новые экраны (`Screen` в `model.rs`), крошки и модуль `src/telegram/bot/shopping_manage.rs`:**
  - `Screen::ShoppingMode { list_id: Uuid, from_lists: bool }` — выбор: `[🗂 По отделам]`, `[↕ По порядку]`, кнопки магазинов `[🏪 <Имя>]`, кнопка `[⚙️ Магазины и отделы]` (ведёт в `Screen::ShoppingManage { back }`), стандартный `nav_row` (`[⬅️ Назад]` и `[🏠 Меню]` при `depth() > 2`, например при `from_lists == true`). При выборе режима вызывается `users::set_shopping_mode`, обновляется `ctx.user = Some(user)`, и экран списка отрисовывается через `present_safe`.
  - `Screen::ShoppingManage { back: Box<Screen> }` (доступен и из `Screen::ShoppingMode`, и из `Screen::Settings` в [`src/telegram/bot/settings.rs`](file:///home/stellalupus/work_home/tasklerq/src/telegram/bot/settings.rs#L157-L186) кнопкой `[🛒 Магазины и отделы]` для `owner` и `member`) — 2 раздела: `[🗂 Отделы (N)]` (`Screen::ShoppingCategories { page, back }`) и `[🏪 Магазины (M)]` (`Screen::ShoppingStores { page, back }`), `nav_row`.
  - `Screen::ShoppingCategories { page: u32, back: Box<Screen> }` — список отделов по `PAGE_SIZE = 8` (тап открывает карточку отдела `Screen::ShoppingCategory { category_id, back }` с `[✏️ Переименовать]`, `[⬆️ Выше]`, `[⬇️ Ниже]`, `[🗑 Удалить]` → `Screen::ConfirmDeleteCategory`), кнопка `[➕ Новый отдел]`.
  - `Screen::ShoppingStores { page: u32, back: Box<Screen> }` — список магазинов (тап открывает `Screen::ShoppingStore { store_id, back }` с `[📋 Порядок отделов]`, `[✏️ Переименовать]`, `[🗑 Удалить]` → `Screen::ConfirmDeleteStore`), кнопка `[➕ Новый магазин]`.
  - `Screen::ShoppingStoreOrder { store_id: Uuid, selected_category_id: Option<Uuid>, page: u32, back: Box<Screen> }` — экран перестановки отделов магазина: тап по отделу выбирает его (помечается `●`), кнопки `[⬆️ Выше]` / `[⬇️ Ниже]` сдвигают выбранный отдел на 1 позицию в `shopping_store_categories`. Перед любым сдвигом, если число строк `shopping_store_categories` для этого магазина меньше числа категорий household, репозиторий материализует полный эффективный порядок отделов (что позволяет сдвигать вниз и последний уже настроенный отдел).
  - `Screen::ItemCategory { item_id: Uuid, page: u32, back: Box<Screen> }` — быстрый выбор категории с карточки открытой покупки (`[🗂 Категория]` рядом с `[✓ Куплено]` в `card.rs`), включая `[✖ Без категории]` и пагинацию по 8 отделов; выбор вызывает `items::update` (обучая или очищая память household) и возвращает на карточку через `present_safe` с баннером. В теле карточки `ListKind::Shopping` строка «Отдел: <Имя>» отображается и для открытой, и для выполненной (`done`) позиции (если категория задана), но кнопка `[🗂 Категория]` показывается только на открытой.
  - **Хлебные крошки и `present_safe`:** `depth()` и `parents()` для поддерева `ShoppingManage` вычисляются динамически через `back` (учитывая вход как из `Settings`, так и из `List -> ShoppingMode` с `from_lists`); в `card::parent_ref_in_chain` (`src/telegram/bot/card.rs:151-165`) добавляется ветка `Screen::ItemCategory`. После всех мутаций в `shopping_manage.rs` и при `TextRoute::ShoppingBlocked` используется безопасный рендер `present_safe` (по образцу `src/telegram/bot/bulk.rs:118-157`): при конкурентном удалении отдела/магазина/списка выполняется мягкая деградация в `ShoppingCategories` / `ShoppingStores` / `Menu` без отката `SAVEPOINT bot_step` и без двойного падения `recover`.
- **Единый редактор (`forms/editor.rs`):**
  - Для `ListKind::Shopping` (во всех целях: `New`, `Item`, `DraftItem`) добавляются `Step::Category`, `EditorField::Category`, поле пагинации `category_page: u32` в `Editor` (по 8 отделов на странице для компактности на мобильных экранах), `ItemDraft.category_id: Field<Uuid>`, `ItemSnapshot.category_id: Option<Uuid>` (`#[serde(default)]`), участие в `merge()` (конфликт версий).
  - В `editor::switch_list` (`src/telegram/bot/forms/editor.rs:1685-1721`) добавляется отдельная проверка `old_kind == ListKind::Shopping && list.kind != ListKind::Shopping` **вне** ветки `if was_shopping != shopping` (иначе переход `Shopping -> Checklist` не очистит категорию), сбрасывающая `draft.category_id = Field::Missing` и `editor.touched.remove(&EditorField::Category)`.
- **Формы ввода названий и маршрутизация текста (`Form`, `routing.rs`, `forms/{mod,actions,view,state}.rs`, `bot/mod.rs`):**
  - В `Form` добавляется `Form::ShoppingText { target: ShoppingTextTarget, back: Screen }` (`NewCategory`, `RenameCategory(Uuid)`, `NewStore`, `RenameStore(Uuid)`) с подсказками «Напишите название отдела» / «Напишите название магазина».
  - Обработчик `Form::ShoppingText` перехватывает `DomainError::Validation` и `DomainError::Conflict` (без порчи транзакции благодаря вложенному `SAVEPOINT` в `shopping.rs`) и перерисовывает `Screen::Form` с конкретным русским баннером (пустое/>64, дубликат имени, достигнут лимит 50/20). Протухшая `Form::ShoppingText` обрабатывается общим возвратом `forms::expired` в `Screen::Menu`.
  - В `TextRoute::classify`: `Screen::Form` с `Form::ShoppingText` → `TextRoute::ShoppingTextField` (ввод принимается в `forms::on_text`); `Screen::ShoppingStoreOrder` → `TextRoute::ShoppingBlocked` (подсказка `None`, при отправке текста в `bot/mod.rs` разбор не запускается и через `present_safe` показывается баннер «Сначала завершите или отмените настройку»); все остальные новые экраны (`ShoppingMode`, `ShoppingManage`, `ShoppingCategories`, `ShoppingCategory`, `ShoppingStores`, `ShoppingStore`, `ItemCategory`, `ConfirmDelete*`) → `TextRoute::General`. Синхронно обновляется unit-тест `every_screen_hint_matches_the_text_route`.
  - Все новые `Screen` и `Action` безопасны при откате на `v0.3.2`–`v0.4.0` (деградируют в `Screen::Menu` / «Это действие уже неактуально.»).

## Risks / Trade-offs

- **Существующие тесты списка покупок и API при переходе на дефолтный режим «По отделам» и `WriteAuth`/`Path<String>`:**
  - В Telegram-тестах (`tests/integration/telegram_screens.rs`, `telegram_flow.rs`) открытые покупки без назначенного отдела попадут под заголовок «Без категории» (сохраняя порядок `position`), а пагинация `Shopping` станет 16 вместо 8 — нужно прогнать весь пакет и проверить/обновить ожидания заголовков/пагинации.
  - В `tests/integration/api.rs` / `http_contract.rs` перевод `items::{list,create,update}` на `Path<String>`+`parse_uuid`, `WriteAuth` и `ApiJson` меняет статус на невалидный UUID в path (`400` → `422` JSON) и для read-only токена с битым JSON (`400` → `403` JSON) — проверяем и обновляем контрактные тесты, сохраняя совместимость с валидными запросами `tasklerq-ha` (без `deny_unknown_fields` и с дефолтом `sort=default`).
- **Реальные лимиты RichMessage при `SHOPPING_PAGE_SIZE = 16`:** по замерам на живом боте ([`docs/telegram-ux.md`](file:///home/stellalupus/work_home/tasklerq/docs/telegram-ux.md#L2347-L2354)), HTML-разметка не учитывается в лимите текста RichMessage (допускается до 500 блоков, 400 кнопок и ~17 490 видимых кириллических символов; 45 000 символов HTML прошли проверку). Страница из 16 позиций + до 16 заголовков отделов (`clip(..., 32)`) + служебные ряды занимает ~40–60 блоков и ~1 200–2 000 видимых символов — менее 15% потолка RichMessage. Пагинация `Step::Category` по 8 отделов делается ради удобства на узком экране смартфона, а не из-за лимита API.
- **Отсутствие встроенного RU-словаря в `0026`:** новые незнакомые товары до первого назначения остаются в «Без категории», зато полностью исключаются конфликты между хардкодом в коде и памятью household; следующим отдельным change (`capture-v5`) поверх уже готового `RawItem.category_id` можно добавить LLM-раскладку для неизвестных позиций с fallback в `None`.
- **Дубликат в `shopping.rs` («Увеличить количество» vs «Добавить отдельно»):** при «Увеличить количество» меняется только `quantity`, категория существующей позиции сохраняется; при «Добавить отдельно» вызывается `items::create` с `Field::Missing`, поэтому новая позиция получает категорию из памяти household.
