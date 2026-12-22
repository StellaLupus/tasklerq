# Design

## Context

Мотивация и границы объёма — в `proposal.md`. Все правки затрагивают серверный
монолит Tasklerq и схему PostgreSQL без изменения публичных HTTP-контрактов и
пользовательских экранов Telegram. Схема должна оставаться аддитивной, чтобы
сохранялся откат тегом на `v0.3.0`.

## Goals / Non-Goals

**Goals:**
- Исключить правку и удаление сообщений в новом чате участника при синхронизации
  старых уведомлений (`notice_sync`).
- Сделать невозможным молчаливый откат AAD секрета при расхождении области ключа
  и `household_id`.
- Учитывать полный маршрут и параметры запроса слота LLM в отпечатке проверки и
  предохранителя, не сохраняя открытые значения `query` и `extra_json` в БД и
  `Debug`.
- Закрыть пробел аудита выпуска одноразовых ссылок консоли и ускорить выборки
  синхронизации уведомлений/сводок без переписывания таблиц.
- Убрать расхождение `created_at` и `sent_at` в retention `outbox` и устранить
  локальные дубли в репозиториях и консоли.

**Non-Goals:**
- Подмена фабрики `reqwest::Client` ради теста сбоя инициализации TLS в
  `TelegramSupervisor`: усложняет боевой код ради ветки, достижимой только при
  сломанном системном окружении.
- Сквозной тест `Bot::handle` на откат savepoint `Ctx::in_step`: сегодня ни одно
  действие бота не пишет в БД до возврата `Fail::User`, а сам механизм
  `SAVEPOINT bot_step` уже проверен напрямую в
  `tests/integration/telegram_steps.rs`. `TODO(тест)` заменяется точным
  комментарием-инвариантом.
- Искусственное воспроизведение TOCTOU-гонок `onboarding.rs:601-607` и
  `onboarding.rs:632`: в последовательном `Bot::handle` эти ветки перекрыты
  ранними проверками `ctx.user.is_some()` и `classify()`; интеграционный тест
  проверяет наблюдаемый контракт (код `own_` не гасится, показывается актуальный
  экран).
- Переписывание существующих записей `llm_slot_checks`: старые записи честно
  переходят в статус «устарел» из-за новых полей в частях отпечатка.

## Decisions

### 1. Сверка чата и окна отправки в `notice_sync` по образцу `digest_sync::sync`

**Решение:** в `CANDIDATE_WHERE` (`src/jobs/notice_sync.rs`) добавляется условие
`AND o.chat_id = u.telegram_chat_id` (как уже фильтрует `digest_sync::sync`) и
убирается устаревший предфильтр `AND d.updated_at >= $1` (`UPDATED_WINDOW_HOURS`):
как и в `digest_sync.rs:47-57`, `updated_at` ставится при постановке в очередь и
не обновляется при отправке, поэтому задержанная доставка с `o.sent_at` внутри
47 часов должна обслуживаться через `o.sent_at >= $2` (по новому индексу
`outbox_sent_at_idx`). В `SyncRow` выбирается `o.chat_id AS outbox_chat_id`, а
`target` возвращает `row.outbox_chat_id`. Предикат проверяется и в начальной
выборке, и при повторном чтении с `FOR UPDATE OF d SKIP LOCKED` (блокируется
строка `notification_deliveries`, а соединение с `users` и `outbox`
перепроверяет совпадение с актуальным `u.telegram_chat_id`).

**Альтернативы:** править сообщение в старом `o.chat_id` даже после смены чата
получателя — отвергнуто: старый чат больше не принадлежит участнику в модели
сервиса (перепривязка, смена аккаунта), и бот не должен слать туда актуальные
имена участников и названия задач.

### 2. Явный отказ `secret_context` при несогласованной паре `(scope, household_id)`

**Решение:** хотя в SQL ограничение `settings_scope_household` (`0020_settings.sql`)
гарантирует `(scope = 'installation') = (household_id IS NULL)` внутри самой
строки БД, код Rust в `settings/mod.rs`, `settings/telegram.rs` и
`rotate_secret_key` сопоставляет область из дескриптора ключа (`SETTING_KEYS`) и
переданный `household_id`. Чтобы ошибка вызывающего кода или расхождение области
ключа с данными не приводили к тихому шифрованию/расшифровке под
инсталляционным AAD, `secret_context(scope, household_id, key)` возвращает
`Result<SecretContext, ...>`:
- `(SettingScope::Installation, None)` → `Ok(SecretContext::installation(key))`;
- `(SettingScope::Household, Some(id))` → `Ok(SecretContext::household(id, key))`;
- `(SettingScope::Household, None)` и `(SettingScope::Installation, Some(_))` →
  `Err`.

При чтении настроек и проверке readiness ошибка контекста отображается в
штатный статус нерасшифровываемости без паники при старте
(`SecretProblem::Undecryptable` в `settings/mod.rs`, `SlotProblem::SecretUndecryptable`
в сборке слотов LLM и `SecretState::Undecryptable` в `settings/telegram.rs`), при
`write_secret` — в явный отказ `SettingError` (вариант несогласованного контекста
области), а при `rotate_secret_key` — в `RotationError::Undecryptable`.

**Альтернативы:** `panic!` / `unreachable!` — отвергнуто для путей чтения и
readiness, чтобы старт сервиса никогда не зависел от содержимого `settings`.

### 3. Маршрут URL и хеши `query`/`extra_json` в `FingerprintParts` и предохранителе

**Решение:** код считает и `query` адреса слота, и значения `extra_json`
потенциально чувствительными (`settings/mod.rs:377`, `loggable_url`), а
`FingerprintParts` сохраняется в `llm_slot_checks.fingerprint_parts jsonb` и
реализует `Debug`. Поэтому в `FingerprintParts` (`src/capture/slot_check.rs`):
- `host` заменяется на `url: String` вида `scheme://host[:port]/path` (клон
  `slot.url` с очищенными `username`, `password`, `query` и `fragment`;
  хвостовой `/` пути нормализуется — удаляется, кроме корня `/`, в соответствии
  с `completions_endpoint` в `src/llm/mod.rs:286`, чтобы `.../v1` и `.../v1/`
  давали один отпечаток; порт включается, только если нестандартный — штатная
  сериализация `url::Url`);
- добавляется `query_hash: Option<String>` — SHA-256 непустой строки
  `slot.url.query()`;
- добавляется `extra_json_hash: Option<String>` — SHA-256 канонического
  `serde_json::to_vec` непустого `slot.extra` (`serde_json::Map` без
  `preserve_order` использует `BTreeMap`, порядок ключей детерминирован).

Открытые значения `query` и `extra_json` ни в `fingerprint_parts`, ни в `Debug`
не попадают. Сохранённый стандарт старых записей по-прежнему читается в SQL
выражением `coalesce(fingerprint_parts->>'titles', 'strict')`
(`src/storage/repositories/llm_slot_checks.rs:56`).

Тот же `slot_check::fingerprint` используется в `src/llm/snapshot.rs` для
переноса состояния предохранителя при пересборке цепочки: смена схемы, пути,
query или `extra_json` теперь также сбрасывает разомкнутый предохранитель. Это
желаемое поведение: если слот разомкнулся из-за неверного пути (`/v1/chat` вместо
`/v1`) или невалидного параметра в `extra_json`, исправление настройки в консоли
сразу возвращает слот в работу без 2-минутного ожидания. Таблица в
`docs/architecture.md` и §3.3/§13 в `docs/llm-capture.md` обновляются синхронно.

**Альтернативы:** развести два разных отпечатка (для проверки и для
предохранителя) — отвергнуто: плодит две похожие сущности и мешает немедленному
восстановлению слота после починки пути или `extra_json` в консоли.

### 4. Аудит выпуска одноразовых ссылок консоли

**Решение:** в `audit_event_type` добавляются `owner_claim_issued` и
`admin_telegram_link_issued` (без добавления в `AuditEventType::MEMBERSHIP`).
Запись `audit::record` выполняется внутри той же транзакции, где выпускается код
(`admin_console::owner::issue` и `admin_console::telegram_link::issue`), с
`Actor::system(ActorType::System)`:
- для `owner_claim_issued`: колонка `household_id` заполнена целевым household
  или `NULL` для пустой инсталляции, payload `{"target": "household" | "empty",
  "expires_at": ...}`;
- для `admin_telegram_link_issued`: `household_id = NULL`, payload
  `{"expires_at": ...}`.

Сам одноразовый код и полная ссылка в payload не попадают. В `src/telegram/bot/settings.rs`
оба варианта маппятся в `"Служебное событие"` для полноты `match`, а устаревшие
doc-комментарии «событие не пишется» в `owner.rs` и `telegram_link.rs`
обновляются.

### 5. Индексы и отсечка `outbox` по моменту завершения

**Решение:** миграция `0028_backend_debt_indexes_and_audit.sql` создаёт обычным
`CREATE INDEX`:
1. `outbox_sent_at_idx ON outbox (sent_at) WHERE status = 'sent'` — обслуживает
   диапазон `o.sent_at >= $…` в `digest_sync::sync`, `coalesce_sent_digests` и
   `notice_sync::sync`;
2. `notification_deliveries_outbox_seq_idx ON notification_deliveries
   (outbox_seq) WHERE outbox_seq IS NOT NULL` — ускоряет `JOIN outbox o ON o.seq
   = d.outbox_seq` и `ON DELETE SET NULL` при очистке `outbox`;
3. `outbox_chat_message_idx ON outbox (chat_id, message_id) WHERE message_id IS
   NOT NULL` — покрывает поиск отправленного сообщения по `(chat_id,
   message_id)` при уборке и отмене запланированных удалений.

В `telegram::outbox::purge` предикат меняется на:
```sql
DELETE FROM outbox
WHERE status IN ('sent', 'skipped', 'dead')
  AND COALESCE(sent_at, dead_at, created_at) < $1
```
Переход в `skipped` (`outbox.rs`) не ставит `sent_at` и `dead_at`, поэтому для
пропущенных строк отсечка идёт от `created_at` (сообщения в чате у них нет), а
для `sent` и `dead` — от момента отправки или окончательного отказа. Сам запрос
`purge` запускается редко и проходит компактную таблицу семейного масштаба
(`COALESCE` частичным индексом `outbox_sent_at_idx` не индексируется, отдельный
функциональный индекс для фоновой очистки не нужен).

Согласованно с этим в `src/jobs/retention.rs` очистка `notification_deliveries`
(идущая сразу после `outbox::purge`) получает условие:
```sql
AND (d.status = 'cancelled' OR d.outbox_seq IS NULL)
```
FK `notification_deliveries.outbox_seq` имеет `ON DELETE SET NULL`
(`0008_notifications.sql:40`): пока строка `outbox` задержанной отправки жива,
`d.outbox_seq IS NOT NULL` и связанная доставка не удаляется по старому
`d.updated_at`; после удаления строки `outbox` поле обнуляется, и доставка
очищается на том же проходе retention.

**Альтернативы:** поднять минимум `RETENTION_OUTBOX_DAYS` до `2` или заводить
колонку `skipped_at` — отвергнуто: первое ломает контракт `0017` и не защищает
задержанные >1 ч отправки, второе добавляет неиспользуемую колонку.

### 6. Локальная дедупликация в репозиториях и консоли

**Решение:**
- `storage::repositories::settings`: общая приватная `fetch_secrets(conn,
  for_update: bool)` строит запрос с суффиксом `FOR UPDATE` по флагу; публичные
  `secrets` и `secrets_for_update` остаются тонкими обёртками.
- Порог задержки очереди: чистая функция `effective_queue_lag_limit(limit:
  Option<Duration>, telegram_active: bool) -> Option<Duration>` в `http::health`
  переиспользуется в `http::health::readiness` и `admin_console::queues::load`.
- Точечное чтение токена: `admin::get_household_token(pool, mode, household_id:
  Option<Uuid>, token_id: Uuid)` (по сигнатуре `admin::list_tokens`) вызывает
  `resolve_household` (сохраняя `404` для мягко удалённого или несуществующего
  household) и уже существующий `storage::repositories::tokens::find_by_id` с
  проверкой `token.household_id == household.id`, заменяя `admin::list_tokens`
  на странице подтверждения отзыва в `admin_console::households`.

## Risks / Trade-offs

- **[Очистка callback-токенов `notice`/`notice_close`]** → `callbacks::purge_expired`
  (`src/jobs/retention.rs`) продолжает ориентироваться на `created_at < outbox_cutoff`:
  для сообщений, задержанных в очереди более чем на 2 часа при
  `RETENTION_OUTBOX_DAYS=1`, кнопка «🗑 Убрать» может истечь раньше 48 часов от
  `sent_at`. Принято как ограниченное исключение без усложнения таблицы токенов.

- **[Сброс статуса проверки слотов LLM после обновления]** → Смена формы
  `FingerprintParts` переведёт ранее сохранённые записи `llm_slot_checks` в
  статус «устарел». Readiness от этого не падает (`llm_slot_unverified`), слоты
  продолжают работать; повторный прогон проверки обновит запись.
- **[Необратимость `ALTER TYPE audit_event_type ADD VALUE`]** → Новые значения не
  входят в `AuditEventType::MEMBERSHIP`, по которому фильтрует
  `audit::membership_journal` (`audit.rs:84-95`), поэтому при откате тегом на
  `v0.3.0` экран журнала в боте новые строки не выбирает и не десериализует; в
  `docs/deployment.md` фиксируется стандартная заметка об аддитивных значениях
  `audit_event_type`.

## Migration Plan

1. Применить миграцию `0028_backend_debt_indexes_and_audit.sql` штатным `tasklerq
   migrate` перед запуском нового образа.
2. После обновления при необходимости перезапустить проверку слотов LLM в консоли
   или через `tasklerq capture-eval`, чтобы снять `llm_slot_unverified`.
3. Откат: возврат тега образа на `v0.3.0` без отката БД (миграция аддитивна).
