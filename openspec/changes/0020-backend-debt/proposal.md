# Proposal

## Why

К выпуску `v0.3.0` в разделах «Известные ограничения» PR #28–#38 накопился технический долг серверной части, безопасности, схемы БД и тестов. Главный дефект — фоновая синхронизация уведомлений (`notice_sync`) не сверяет чат доставки `outbox.chat_id` с текущим `users.telegram_chat_id` и при смене чата участника способна поставить правку с названием задачи в чужое сообщение нового чата; рядом — молчаливый откат контекста шифрования секрета при несогласованной паре `(scope, household_id)`, неполный отпечаток слота LLM (без схемы, пути, query и `extra_json`), отсутствие аудита выпуска ссылок `own_` и `adm_`, раннее удаление задержанных строк `outbox` при малом `RETENTION_OUTBOX_DAYS`, недостающие индексы выборок синхронизации и локальные дубли в репозиториях и консоли.

## What Changes

**Безопасность, корректность и аудит**
- `notice_sync` (`src/jobs/notice_sync.rs`) отбирает только доставки с `o.chat_id = u.telegram_chat_id`, берёт `chat_id` из строки `outbox` и снимает устаревший предфильтр `d.updated_at >= $1` (опираясь на `o.sent_at >= $2`, как уже делает `digest_sync::sync`): доставки в прежний чат получателя не правят и не удаляют сообщения в его новом чате, а задержанные в очереди доставки корректно синхронизируются в окне 47 ч от `sent_at`.
- `secret_context` (`src/settings/mod.rs`) возвращает ошибку для несогласованных пар `(SettingScope::Household, None)` и `(SettingScope::Installation, Some(_))` вместо молчаливого отката к `SecretContext::installation`: инвариант изоляции AAD закрепляется в коде до появления настроек уровня household.
- Отпечаток слота LLM (`src/capture/slot_check.rs`, переиспользуется `src/llm/snapshot.rs`) включает нормализованный маршрут `scheme://host[:port]/path` без учётных данных/query/fragment и SHA-256 от канонических `query` и `extra_json` (сами значения `query` и `extra_json` в `fingerprint_parts` не сохраняются). Смена схемы, пути, query или `extra_json` переводит сохранённую проверку в статус «устарел» и сбрасывает разомкнутый предохранитель слота; смена токена по-прежнему сохраняет и проверку, и предохранитель.
- Выпуск одноразовой ссылки-claim владельца (`admin_console::owner::issue`) и ссылки привязки Telegram администратора (`admin_console::telegram_link::issue`) записывает события аудита `owner_claim_issued` и `admin_telegram_link_issued` без секретного кода (аддитивное расширение `audit_event_type`, без включения в `AuditEventType::MEMBERSHIP`).

**Хранилище, индексы и retention**
- Новая аддитивная миграция `0028_backend_debt_indexes_and_audit.sql` добавляет значения `audit_event_type` (`owner_claim_issued`, `admin_telegram_link_issued`) и три частичных индекса: `outbox (sent_at) WHERE status = 'sent'`, `notification_deliveries (outbox_seq) WHERE outbox_seq IS NOT NULL` и `outbox (chat_id, message_id) WHERE message_id IS NOT NULL`.
- `telegram::outbox::purge` сравнивает с отсечкой `COALESCE(sent_at, dead_at, created_at) < $1` вместо `created_at < $1`, а очистка `notification_deliveries` в `src/jobs/retention.rs` не удаляет `sent`-доставки, пока их `outbox_seq` ссылается на живую строку `outbox` (`AND (d.status = 'cancelled' OR d.outbox_seq IS NULL)`): задержанное в очереди сообщение и его доставка гарантированно переживают 48 часов после `sent_at` даже при `RETENTION_OUTBOX_DAYS=1`.

**Гигиена кода и тесты**
- Запросы `secrets` и `secrets_for_update` в `storage::repositories::settings` объединяются через общую внутреннюю выборку без дублирования SQL и маппинга.
- Условие применения порога задержки очереди («порог задан и поколение Telegram активно») выносится в общую чистую функцию и переиспользуется в `http::health` и `admin_console::queues`.
- Страница подтверждения отзыва API-токена в консоли (`admin_console::households`) читает один токен через `admin::get_household_token` (`resolve_household` + `tokens::find_by_id` с проверкой `household_id`) вместо загрузки полного списка токенов.
- Добавляется интеграционный тест наблюдаемого поведения `Bot::handle` на случай, когда отправитель открыл форму онбординга по ссылке-claim пустой инсталляции (`own_`), до финального шага стал активным участником household и отправил завершение формы: код `own_` не гасится впустую, показывается актуальный экран.

## Non-goals

- Изменения пользовательского интерфейса Telegram-бота из PR #34, #36–#38 — вынесены в `0022-bot-ux-debt`.
- Интеграция с LLM-агентом Home Assistant Assist и уточнение `speech` при fallback внешнего capture — вынесены в `0021-ha-assist-agent`.
- Переобучение резервной модели LLM и правка промпта `capture-v4` — эксплуатационный трек вне этого change.
- Искусственные швы ради тестов на недостижимые без подмены ветки: сбой `reqwest::Client::builder().build()` при старте поколения Telegram, обе TOCTOU-ветки гонки в `onboarding.rs:601-607` и `!onboarded.created` в `onboarding.rs:632` (перекрыты ранними проверками `ctx.user.is_some()` и `classify()` в последовательном `Bot::handle`) и сквозной тест `Bot::handle` на откат savepoint `Ctx::in_step` (пока ни одно действие бота не пишет в БД до `Fail::User`, сам savepoint покрыт в `tests/integration/telegram_steps.rs`).
- Перевод очистки callback-токенов `notice`/`notice_close` (`callbacks::purge_expired`) с `created_at` на `outbox.sent_at` — отдельное известное ограничение для длительно задержанных сообщений.
- Изменение принятых архитектурных компромиссов v0.3 (лимит `/admin` в памяти, открытый payload ссылки восстановления в `outbox` до отправки с последующим затиранием, IPv4 в `ADMIN_TRUSTED_PROXIES`, `FOR UPDATE` без `SKIP LOCKED` при вытеснении ручной сводки, независимые 30-секундные циклы `DomainTicker` и планировщика).

## Capabilities

### New Capabilities

<!-- Новых capability не вводится. -->

### Modified Capabilities

- `notifications-reminders`: требование совпадения чата строки `outbox` и текущего `telegram_chat_id` получателя при фоновой синхронизации отправленных уведомлений.
- `admin-console`: явный отказ при построении контекста шифрования секрета с несогласованной парой области и `household_id`; запись в аудит выпуска ссылки-claim владельца и ссылки привязки Telegram администратора.
- `llm-backends`: включение маршрута `scheme://host[:port]/path` и хешей `query` и `extra_json` в отпечаток слота без сохранения секретных значений.
- `deployment-operations`: отсчёт retention завершённых строк `outbox` от момента отправки или отказа (для пропущенных — от постановки).

## Impact

- Миграции БД: `migrations/0028_backend_debt_indexes_and_audit.sql` (аддитивная: `ALTER TYPE audit_event_type ADD VALUE IF NOT EXISTS` и три частичных индекса; обратная совместимость с откатом тегом сохранена).
- Код:
  - `src/jobs/notice_sync.rs`, `src/jobs/retention.rs`;
  - `src/settings/mod.rs`, `src/settings/telegram.rs`, `src/storage/repositories/settings.rs`;
  - `src/capture/slot_check.rs`, `src/capture/slot_status.rs`, `src/llm/snapshot.rs`;
  - `src/domain/identity.rs`, `src/telegram/bot/settings.rs`, `src/admin_console/owner.rs`, `src/admin_console/telegram_link.rs`;
  - `src/admin/mod.rs`, `src/storage/repositories/tokens.rs`, `src/admin_console/households.rs`;
  - `src/http/health.rs`, `src/admin_console/queues.rs`;
  - `src/telegram/outbox.rs`, `src/telegram/bot/mod.rs`.
- Тесты: `tests/integration/migrations.rs`, `tests/integration/notifications.rs`, `src/settings/tests.rs`, `src/capture/slot_check.rs`, `tests/integration/admin_console.rs`, `tests/integration/retention.rs`, `tests/integration/telegram_steps.rs`.
- Документация: `docs/deployment.md`, `docs/llm-capture.md`, `docs/architecture.md`, `docs/domain-model.md`.
