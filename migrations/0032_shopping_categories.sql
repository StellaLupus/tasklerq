-- Категории покупок (`shopping_categories`), профили магазинов
-- (`shopping_stores`, `shopping_store_categories`), память автокатегоризации
-- (`shopping_category_memory`) и nullable-колонка `items.category_id`
-- (0026-shopping-categories, design, раздел 1).
--
-- Миграция строго аддитивна и совместима с PostgreSQL 15+: используются
-- `ON DELETE SET NULL (category_id)` и `gen_random_uuid()` (без `uuidv7()`).
-- Откат образа на схемы `0001..0031` безопасен при
-- `MIGRATOR.set_ignore_missing(true)`: старый код использует явный
-- `ITEM_COLUMNS` и не обращается к новым таблицам и колонке `category_id`.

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

INSERT INTO shopping_categories (id, household_id, name, position)
SELECT gen_random_uuid(), h.id, d.name, d.position
FROM households AS h
CROSS JOIN (
    VALUES
        ('Овощи и фрукты', 0),
        ('Молочное и яйца', 1),
        ('Мясо и рыба', 2),
        ('Хлеб и выпечка', 3),
        ('Бакалея и крупы', 4),
        ('Заморозка', 5),
        ('Напитки', 6),
        ('Сладости и снеки', 7),
        ('Бытовая химия и дом', 8),
        ('Гигиена и уход', 9),
        ('Аптека', 10)
) AS d (name, position)
WHERE h.deleted_at IS NULL
ON CONFLICT DO NOTHING;
