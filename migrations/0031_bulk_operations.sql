-- Таблица истории массовых операций (`bulk_operations`) для батчевого undo и
-- retention (0025-bulk-operations, design, раздел 4).
--
-- Миграция строго аддитивна: создаётся только новая таблица и её индексы,
-- существующие таблицы, колонки и ограничения не изменяются. Откат образа на
-- схемы `0001..0030` безопасен при `MIGRATOR.set_ignore_missing(true)`: старый
-- код не обращается к `bulk_operations`.

CREATE TABLE bulk_operations (
    id            UUID PRIMARY KEY,
    household_id  UUID NOT NULL REFERENCES households(id) ON DELETE CASCADE,
    actor_user_id UUID REFERENCES users(id) ON DELETE SET NULL,
    actor_type    actor_type NOT NULL,
    operation     TEXT NOT NULL CHECK (
        operation IN ('reschedule', 'move_list', 'assign', 'delete', 'complete')
    ),
    entries       JSONB NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    undone_at     TIMESTAMPTZ
);

CREATE INDEX bulk_operations_household_created_idx
    ON bulk_operations (household_id, created_at DESC);

CREATE INDEX bulk_operations_created_at_idx
    ON bulk_operations (created_at);
