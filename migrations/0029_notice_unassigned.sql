-- Расширение `notification_deliveries.closed_reason` значением `'unassigned'`
-- для закрытия уведомлений о назначении при снятии исполнителя с задачи
-- (0022-bot-ux-debt, design, решение 2).
--
-- Миграция аддитивна: заменяется только именованный CHECK (`DROP CONSTRAINT` +
-- `ADD CONSTRAINT`), таблица `notification_deliveries` и существующие строки
-- не переписываются. Колонка `closed_reason` имеет тип `text` (не PG enum),
-- поэтому откат образа на `v0.3.0` при наличии строк с `'unassigned'`
-- безопасен: старый код игнорирует неизвестное значение в `notice_sync`.

ALTER TABLE notification_deliveries
    DROP CONSTRAINT notification_deliveries_closed_reason,
    ADD CONSTRAINT notification_deliveries_closed_reason CHECK (
        closed_reason IS NULL
        OR closed_reason IN ('completed', 'assigned', 'unassigned')
    );
