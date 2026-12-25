-- Гибкие напоминания на уровне элемента (`items.{reminder_mode, reminder_offsets,
-- remind_at}`) и привязка доставок сводки к сохранённому виду
-- (`notification_deliveries.digest_view_id`, без FK на `saved_views`)
-- (0027-flexible-reminders, design, раздел 1).
--
-- Миграция строго аддитивна и совместима с PostgreSQL 15+: все новые колонки
-- nullable (`DEFAULT NULL`), без `uuidv7()` и без переписывания таблиц.
-- Откат образа на схемы `0001..0032` безопасен при
-- `MIGRATOR.set_ignore_missing(true)`: запросы `items` и `notification_deliveries`
-- используют явные списки колонок и не обращаются к новым полям.

ALTER TABLE items
    ADD COLUMN reminder_mode TEXT
        CHECK (reminder_mode IS NULL OR reminder_mode IN ('default', 'mute', 'custom')),
    ADD COLUMN reminder_offsets INTEGER[],
    ADD COLUMN remind_at TIMESTAMPTZ;

ALTER TABLE items
    ADD CONSTRAINT items_reminder_offsets_chk
    CHECK (
        (reminder_mode IS DISTINCT FROM 'custom' AND reminder_offsets IS NULL)
        OR (
            reminder_mode IS NOT DISTINCT FROM 'custom'
            AND reminder_offsets IS NOT NULL
            AND cardinality(reminder_offsets) BETWEEN 1 AND 3
        )
    );

ALTER TABLE items
    ADD CONSTRAINT items_reminder_mute_remind_at_chk
    CHECK (reminder_mode IS DISTINCT FROM 'mute' OR remind_at IS NULL);

CREATE INDEX idx_items_remind_at_open
    ON items (remind_at)
    WHERE status = 'open' AND deleted_at IS NULL AND remind_at IS NOT NULL;

ALTER TABLE notification_deliveries
    ADD COLUMN digest_view_id UUID;
