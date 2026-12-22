-- Индексы для синхронизации и уборки уведомлений/сводок и аудит выпуска
-- одноразовых ссылок консоли (design, решения 4 и 5):
-- `outbox_sent_at_idx` — диапазон `sent_at` для отправленных сообщений в
-- `digest_sync`, `coalesce_sent_digests` и `notice_sync`.
-- `notification_deliveries_outbox_seq_idx` — связь `notification_deliveries`
-- с `outbox` и `ON DELETE SET NULL` при очистке `outbox`.
-- `outbox_chat_message_idx` — поиск отправленного сообщения по `(chat_id,
-- message_id)` при уборке и отмене запланированных удалений.
-- В конце файла добавляются значения `owner_claim_issued` и
-- `admin_telegram_link_issued` в `audit_event_type`.
--
-- Миграция аддитивна: существующие таблицы и строки не переписываются, новые
-- значения enum внутри миграции не используются.

CREATE INDEX outbox_sent_at_idx
    ON outbox (sent_at)
    WHERE status = 'sent';

CREATE INDEX notification_deliveries_outbox_seq_idx
    ON notification_deliveries (outbox_seq)
    WHERE outbox_seq IS NOT NULL;

CREATE INDEX outbox_chat_message_idx
    ON outbox (chat_id, message_id)
    WHERE message_id IS NOT NULL;

ALTER TYPE audit_event_type ADD VALUE IF NOT EXISTS 'owner_claim_issued';
ALTER TYPE audit_event_type ADD VALUE IF NOT EXISTS 'admin_telegram_link_issued';
