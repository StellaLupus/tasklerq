-- Таблица сохранённых видов поиска (`saved_views`) для областей `household` и
-- `personal` (0024-filters-saved-views, design, раздел 4).
--
-- Миграция строго аддитивна: создаётся только новая таблица и её индексы,
-- существующие таблицы, колонки и ограничения не изменяются. Откат образа на
-- `v0.3.2` безопасен при `MIGRATOR.set_ignore_missing(true)`: старый код не
-- обращается к `saved_views`.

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
