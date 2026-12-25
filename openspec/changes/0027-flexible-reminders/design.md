# Design

## Context

Текущие инварианты и выявленные ловушки в кодовой базе:
- [`NotificationSettings::from_settings`](file:///home/stellalupus/work_home/tasklerq/src/domain/settings.rs#L110-L135) при ошибке `validate()` сбрасывает **все** настройки уведомлений пользователя в `Default`. В прежней версии `lead_minutes` валидируется строго в `5..=1440`. Поэтому при расширении горизонта до 7 дней (`10080` мин) поле `lead_minutes` обязано оставаться в `5..=1440`, новые поля хранятся с `#[serde(default)]`, а `#[serde(other)]` используется только для толерантного чтения JSONB/снимков из БД (но **не** во входных HTTP write DTO!).
- PG enum `notification_kind` (`reminder | digest | assignment | snooze`, [`notifications.rs:17-28`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/notifications.rs#L17-L28)) декодируется через `sqlx::Type`: добавлять новые значения enum небезопасно для отката образа. Все новые типы/шаги кодируются в `occurrence_key` поверх существующих `reminder` и `digest`.
- Формат `occurrence_key` жёстко связан в 5 точках: `plan_reminders` ([`scheduler.rs:342-447`](file:///home/stellalupus/work_home/tasklerq/src/jobs/scheduler.rs#L342-L447)), `NoticeRow` (`item_valid`, `in_window`, `reminder_stale`, `digest_stale` в [`notice.rs:106-270`](file:///home/stellalupus/work_home/tasklerq/src/jobs/notice.rs#L106-L270)), `reminder_intended` / `digest_intended` ([`scheduler.rs:290-309`](file:///home/stellalupus/work_home/tasklerq/src/jobs/scheduler.rs#L290-L309), [`digest.rs:185-191`](file:///home/stellalupus/work_home/tasklerq/src/jobs/digest.rs#L185-L191)), `notice_sync::occurrence_matches` ([`notice_sync.rs:231-243`](file:///home/stellalupus/work_home/tasklerq/src/jobs/notice_sync.rs#L231-L243)) и `replace_previous_reminders` ([`notifications.rs:550-586`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/notifications.rs#L550-L586)).
- События (`ListKind::Events`) никогда не переходят в `status = 'done'` (`calendar-events/spec.md:115`) и после окончания остаются `status = 'open' AND deleted_at IS NULL`: без проверки `!events::is_past(...)` в `plan_reminders`, `find.rs` и `retention.rs` прошедшие события вызовут бесконечный цикл `pending ↔ cancelled` по `at:<ts>`, попадут в сводку по виду без `due` и навсегда останутся в `notification_deliveries`.
- `digest_items` десериализуется в `Vec<DigestSnapshotItem>` с `DigestSection` без `#[serde(other)]` ([`digest.rs:222-230,493-496`](file:///home/stellalupus/work_home/tasklerq/src/jobs/digest.rs#L222-L230)), поэтому метаданные привязки сводки к виду хранятся в отдельной nullable-колонке `notification_deliveries.digest_view_id`.
- `digest_sync.rs:74-79` проверяет отсутствие более новой сводки по `newer.status IN ('pending', 'sent')` без `newer.outbox_seq IS NOT NULL`, что при записи пропущенной пустой сводки со статусом `sent` остановит live-обновление предыдущей сводки.
- `retention.rs:275-294` допускает `OUTBOX_MIN_RETENTION_HOURS = 48`: при горизонте 7 дней, `remind_at` и `#overdue:` удаление `sent`-доставки раньше закрытия задачи вызовет бесконечное повторное планирование.
- `batch.rs` использует `ReleaseMode::Manual` в 3 местах (`deferred_row_sql` `L94-103`, `restore_snooze_time` `L223-230`, ветка `candidates.len() == 1` `L277-285`) + `commit_release` (`L523`), а `delivery.rs:107-112` (`reschedule_if_changed`) пишет `deferred = deferred OR $3` и не умеет сбрасывать `deferred = false`.
- В боте (`settings.rs:704,727` и `forms/actions.rs:173,207`) сейчас `users::update_profile` (`users FOR UPDATE`) вызывается ДО `finish_settings_change` (`recipient_lock`), и `finish_settings_change` намеренно разносит `prepare_release` (до `ctx.present(screen)`) и `commit_release` (после `ctx.present(screen)`).
- `admin/mod.rs:827-833` (`reminders_for`) сканирует `item_id: Uuid` без `AND item_id IS NOT NULL` и падает при наличии строк сводок.

## Goals / Non-Goals

**Goals:**
- Реализовать все 4 блока гибких напоминаний и порогов в одном строго аддитивном change `0027-flexible-reminders` (миграция `0033`, безопасный откат на `0001..0032`):
  1. Порог приоритета, `urgent_bypass_quiet_hours` (с немедленным выпуском из бота и HTTP API), `digest_skip_empty`.
  2. До 3 смещений (5..10080 мин, до 7 дней) раздельно для задач и событий, напоминание накануне для вседневных (`#d1`), расширенный snooze (15м / 1ч / 3ч / Завтра в `<all_day_time>`).
  3. Per-item `reminder_mode` (`default | mute | custom`), `reminder_offsets`, `remind_at` (в т.ч. для задач без срока и событий) в БД, домене, карточке, редакторе, `undo`, REST API и `admin::export`.
  4. Повторы по просроченным задачам (4/12/24 ч, макс. 1..3, защита от шторма и учёт snooze), утренняя/ручная сводка по `saved_view_id`, вечерняя сводка на завтра + просроченные, REST API `GET/PATCH /api/v1/members/{id}/notifications` и защита `retention`.

**Non-Goals:**
- Изменения `capture-v4`, `Capture-0.8B`, `RawItem` (шаг напоминаний скрыт в `EditorTarget::DraftItem`) и Python-кода `tasklerq-ha`.
- Напоминания для `Shopping`/`Checklist`, расписание тихих часов по дням недели, агрегатные алерты «≥ N просроченных», импорт JSON.

## Decisions

### 1. Схема БД и миграция `0033_flexible_reminders.sql`

```sql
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
            reminder_mode = 'custom'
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
```

**Гарантии БД и отката (`0033 → 0032`):**
- Все новые колонки nullable (`DEFAULT NULL`), все запросы `items` используют явный `ITEM_COLUMNS` без `SELECT *`, `notification_deliveries` также не использует `SELECT *` — старый образ с миграциями `0001..0032` (`MIGRATOR.set_ignore_missing(true)`) запускается и работает без ошибок.
- `notification_deliveries.digest_view_id` намеренно без FK на `saved_views`: удаление вида не блокируется и не затирает историю доставленных сводок, а при рендере/нажатии «Показать ещё» видимость вида проверяется через `saved_views::get_visible`.
- Диапазон каждого элемента `reminder_offsets` (`5..=10080`), уникальность и сортировка по убыванию валидируются в домене; в `ItemRow` колонка `INTEGER[]` читается как `Option<Vec<i32>>` и безопасно преобразуется в `Option<Vec<u16>>` через `u16::try_from` (без паники).
- Интеграционный тест отката в [`tests/integration/migrations.rs`](file:///home/stellalupus/work_home/tasklerq/tests/integration/migrations.rs) использует `copy_migrations_through(32, &dir)`.

### 2. Домен: `NotificationSettings`, `ItemPriority`, строгие HTTP-enum и per-item поля

**Ранжирование `ItemPriority` (`src/domain/models.rs`) и строгие входные DTO (`src/http/api/dto.rs`):**
- Для `ItemPriority` (`Low`, `Normal`, `High`, `Urgent`) добавляется `PartialOrd, Ord` в порядке `Low < Normal < High < Urgent` (сохраняя текущую `serde`-сериализацию).
- Доменные enum-ы для чтения БД/JSONB (`DigestScope`, `ReminderMinPriority`, `ItemReminderMode`) имеют `#[serde(other)]` на дефолтном варианте ради безопасного отката `0033 → 0032 → 0033`.
- **Критично для HTTP API:** во входных write DTO (`CreateItemRequest`, `UpdateItemRequest` / `ItemPatchInput`, `UpdateMemberNotificationsRequest`) для `DigestScope`, `ReminderMinPriority` и `ItemReminderMode` используются **строгие input-enum без `#[serde(other)]`** (конвертируемые в доменные enum-ы через `From`), чтобы любая опечатка (`"reminder_mode": "muted"`, `"reminder_min_priority": "critical"`, `"digest_scope": "family"`) гарантированно отклонялась `422`, а не молча сбрасывала значение в `Default`/`All`.
- `ReminderMinPriority::matches(&self, priority: ItemPriority) -> bool`: `All` → `true`; `Normal` → `>= Normal`; `High` → `>= High`; `Urgent` → `== Urgent`. Для `ListKind::Events` порог приоритета не применяется.

**Расширение `NotificationSettings` (`src/domain/settings.rs`, rollback-safe JSONB):**
- Константы: `MIN_LEAD_MINUTES = 5`, `MAX_LEAD_MINUTES = 1440` (не меняются для старого поля), `MAX_REMINDER_OFFSET_MINUTES = 10_080` (7 дней), `MAX_REMINDER_OFFSETS = 3`, `ALLOWED_OVERDUE_REPEAT_HOURS = [4, 12, 24]`, `MAX_OVERDUE_REPEAT = 3`, `DEFAULT_ALL_DAY_EVE_TIME = "20:00"`, `DEFAULT_EVENING_DIGEST_TIME = "20:00"`.
- Новые поля `NotificationSettings` (все `#[serde(default)]`):
  - `task_reminder_offsets: Vec<u16>` (при чтении из старого JSONB `[]` → эффективный список `[lead_minutes]`; при сохранении и в ответе `GET /members/{id}/notifications` нормализуется в `1..=3` уникальных значения `5..=10080`, отсортированных по убыванию);
  - `event_reminder_offsets: Vec<u16>` (`[]` означает «наследовать от задач»; если не пусто — `1..=3` уникальных значения `5..=10080`, отсортированных по убыванию);
  - `all_day_eve_enabled: bool` (`false`), `all_day_eve_time: String` (`"20:00"`, `HH:MM`);
  - `reminder_min_priority: ReminderMinPriority` (`All`);
  - `urgent_bypass_quiet_hours: bool` (`false`);
  - `overdue_repeat_enabled: bool` (`false`), `overdue_repeat_hours: u16` (`24`), `overdue_repeat_max: u8` (`3`), `overdue_min_priority: ReminderMinPriority` (`All`);
  - `digest_skip_empty: bool` (`false`);
  - `digest_view_id: Option<Uuid>` (`None`);
  - `evening_digest_enabled: bool` (`false`), `evening_digest_time: String` (`"20:00"`, `HH:MM`).
- **Синхронизация legacy `lead_minutes` (только на записи, не в `from_settings`!):**
  - При любом сохранении настроек (Telegram или HTTP API) `lead_minutes` выставляется в минимальное смещение из `effective_task_offsets()`, зажатое в `5..=1440`.
  - В `NotificationSettings::validate()` (используемом в `from_settings` при чтении БД) расхождение между `lead_minutes` и `task_reminder_offsets` **не** считается ошибкой (иначе цикл `0033 → 0032` с правкой `lead_minutes` `→ 0033` сбросил бы все настройки в `Default`).
  - В `PATCH /api/v1/members/{id}/notifications`: передача только `lead_minutes` обновляет `task_reminder_offsets = vec![lead_minutes]`; `task_reminder_offsets: []` → `422`; `event_reminder_offsets: []` или `null` → валидный сброс к наследованию от задач; одновременная передача `lead_minutes` и `task_reminder_offsets`, не согласующихся по правилу `min().clamp(5, 1440)`, → `422`.

**Per-item модель (`src/domain/models.rs`, `validation.rs`, `items/{row,write,lifecycle}.rs`, `jobs/domain.rs`):**
- `ItemReminderMode`: `#[default] #[serde(other)] Default` (`"default"`) | `Mute` (`"mute"`) | `Custom` (`"custom"`).
- На `Item` (все 3 поля с `#[serde(default)]` для совместимости с историческими снимками `item_events`): `reminder_mode: ItemReminderMode`, `reminder_offsets: Option<Vec<u16>>`, `remind_at: Option<DateTime<Utc>>` (`DB NULL` в `reminder_mode` маппится в `ItemReminderMode::Default`).
- В `NewItem` и `ValidatedItem` (обычные Rust-структуры без serde): `reminder_mode: Option<ItemReminderMode>`, `reminder_offsets: Option<Vec<u16>>`, `remind_at: Option<DateTime<Utc>>`.
- В `ItemPatch`: `#[serde(default)]` поля `reminder_mode: Field<ItemReminderMode>`, `reminder_offsets: Field<Vec<u16>>`, `remind_at: Field<DateTime<Utc>>`.
- **Правила валидации (`validate_fields_for_kind` и `items::update`):**
  - `ListKind::Shopping | ListKind::Checklist`: не-дефолтный `reminder_mode` (`Mute`/`Custom`), `reminder_offsets = Some/Value` или `remind_at = Some/Value` → `DomainError::Validation` (`422`).
  - `ListKind::Tasks | ListKind::Events`:
    - `reminder_mode == Field::Null` в `PATCH` трактуется как сброс в `ItemReminderMode::Default` (с автоочисткой `reminder_offsets`, если `reminder_offsets` не передан как конфликтующий `Field::Value(_)`).
    - `reminder_mode == Custom`: итоговый `reminder_offsets` обязателен, `1..=3` уникальных значения в `5..=10080`, канонически сортируется по убыванию (пустой, `> 3`, вне `5..=10080` или дубликаты → `422`).
    - `reminder_mode == Default`: явный `reminder_offsets = Field::Value(_)` в том же запросе → `422`; при смене `Custom → Default` с `reminder_offsets = Field::Missing` старый `reminder_offsets` очищается в `NULL`.
    - `reminder_mode == Mute`: явный `reminder_offsets = Field::Value(_)` или `remind_at = Field::Value(_)` → `422`; при смене на `Mute` с `Missing` для `reminder_offsets`/`remind_at` они очищаются в `NULL`; если в БД элемент уже `Mute`, а `PATCH` передаёт `reminder_mode = Missing` и `remind_at = Value(_)` (или `reminder_offsets = Value(_)`) → `422` по проверке итогового состояния.
    - `remind_at` при `Default`/`Custom` разрешён для `Tasks` (включая задачи без `due_at`/`due_date`) и `Events`.
  - Все 3 поля участвуют в `unchanged` ([`items/write.rs:694-708`](file:///home/stellalupus/work_home/tasklerq/src/storage/repositories/items/write.rs#L694-L708)).
- **Повторяющиеся элементы и `undo`:**
  - `items::lifecycle::complete_with_event` (`Some(next)`) и `jobs::domain::apply_event_advance` сохраняют `reminder_mode` и `reminder_offsets`, но сбрасывают `remind_at = NULL`.
  - `lifecycle::restore_snapshot` (`reopen`/`revert_completion`) и `lifecycle::restore_from_snapshot` (`undo_last`/`bulk::undo`) восстанавливают все 3 поля из снимка `before`.

### 3. Планировщик, структурированный `occurrence_key`, тихие часы и `retention`

**Структурированный `occurrence_key` (`src/jobs/keys.rs`):**
```text
Timed offset:     <rfc3339_utc>#m<offset>          (legacy 0032: <rfc3339_utc>)
All-day in-day:   date:YYYY-MM-DD#d0               (legacy 0032: date:YYYY-MM-DD)
All-day eve:      date:YYYY-MM-DD#d1
One-shot remind:  at:<rfc3339_utc>
Overdue repeat:   <base>#overdue:<1..=3>           (base = <rfc3339_utc> | date:YYYY-MM-DD)
Morning digest:   digest:YYYY-MM-DD
Evening digest:   digest:YYYY-MM-DD#evening
Manual digest:    digest:YYYY-MM-DD#manual:<unix_ms>
```
- **Совместимость и дедупликация legacy-ключей `0032 → 0033`:**
  - Все 5 точек чтения (`NoticeRow::{item_valid, in_window, reminder_stale}`, `reminder_intended`, `notice_sync::occurrence_matches`) продолжают понимать голые legacy-ключи `<rfc3339>` (используя `effective_task/event_offsets()` или `lead_minutes`) и `date:YYYY-MM-DD` (как `#d0`), поэтому уже ожидающие (`pending`/`deferred`) записи `0032` не отменяются при апгрейде.
  - В `plan_reminders` учитываются только legacy-строки со `status IN ('pending', 'sent')` (никогда `cancelled`!): при `pending` legacy-строке новые шаги этого вхождения не создаются; при `sent` legacy-строке подавляются `#d0` для `date:` и любые `#m<offset>` с `due_at - offset <= COALESCE(o.sent_at, legacy.created_at)` для timed-вхождений.
- **Все 5 мест обработки `occurrence_key` обновляются синхронно:**
  1. `plan_reminders` (`scheduler.rs`): SQL выбирает кандидатов (`i.status = 'open' AND i.deleted_at IS NULL AND NOT l.is_archived AND l.kind IN ('tasks','events')`) по 4 условиям: (a) timed `i.due_at > $now AND i.due_at <= $now + 10080 min`, (b) all-day `i.due_date BETWEEN $utc_today - 1d AND $utc_today + 2d` (учитывая пояса до UTC+14 для `#d1`), (c) `i.remind_at IS NOT NULL AND i.remind_at <= $now`, (d) просроченные `l.kind = 'tasks'` (`i.due_at < $now` или `i.due_date <= $utc_today` с точной проверкой `due_date < user_local_today` в Rust). В выборку добавляются `l.kind`, `i.priority`, `i.reminder_mode`, `i.reminder_offsets`, `i.remind_at`. Фильтрация и расчёт ключей в Rust:
     - При `!settings.reminders_enabled` (мастер-выключатель) или `item.reminder_mode == Mute` не планируется ни одно напоминание (вкл. `custom`, `remind_at`, `#overdue:`).
     - Для `ListKind::Events` с `remind_at <= now` не планируется `at:<ts>`, если `events::is_past(..., now)` (исключает бесконечный цикл `pending ↔ cancelled` для прошедших событий!).
     - Для `ListKind::Tasks` по дедлайновым смещениям и `#d0`/`#d1` проверяется `settings.reminder_min_priority.matches(item.priority)`; при `reminder_mode == Custom` и для `remind_at` явный выбор на элементе перекрывает `reminder_min_priority` (но подчиняется `reminders_enabled`).
     - Эффективные смещения timed-элемента: `Custom(offsets)` → `offsets`, иначе `effective_task_offsets()` / `effective_event_offsets()`. Если на момент планирования уже наступили сразу несколько смещений (напр., задача создана за 30 мин при `[10080, 1440, 60]`), планируется **только одно ближайшее прошедшее смещение** (без спама тремя сообщениями).
     - Для вседневного элемента: `#d0` в `due_date` в `all_day_time`; при `Custom(offsets)` `#d1` включается тогда и только тогда, когда в `offsets` есть значение `>= 1440` (в `all_day_eve_time`), а при `Default` — по `settings.all_day_eve_enabled` (в `all_day_eve_time`).
     - Для просроченных задач (`l.kind == Tasks`, `reminders_enabled`, `overdue_repeat_enabled`, `reminder_mode != Mute`, `overdue_min_priority.matches(priority)`, нет `pending` snooze этого пользователя по текущему `origin_key`):
       - База слота `k` (`1..=overdue_repeat_max`): `due_at + k * repeat_hours` (timed) или `(due_date + 1) at all_day_time + (k - 1) * repeat_hours` (all-day).
       - Источник времени фактической отправки прошлых слотов и `snooze` — `COALESCE(o.sent_at, o.created_at, GREATEST(d.created_at, d.scheduled_at))` через `LEFT JOIN outbox o ON o.seq = d.outbox_seq` для `d.status = 'sent'` (никогда `d.updated_at` и не голый `d.created_at`, чтобы пока `outbox` в ретраях для «Завтра в 09:00» время не откатывалось к моменту нажатия кнопки), строго с фильтром `s.user_id = d.user_id AND s.item_id = d.item_id AND s.origin_key = snooze_origin(i.due_at, i.due_date)`; для `last_overdue_sent_at` дополнительно ограничивать тем же базовым вхождением `s.occurrence_key LIKE base || '#overdue:%' AND s.id <> d.id` (чтобы прошлый `#overdue:` повторяющейся задачи не сдвигал `#overdue:1` нового вхождения).
       - Если был доставленный `snooze`, целевое время следующего повтора `>= last_snooze_sent_at + repeat_hours`.
       - **Анти-шторм (catch-up guard):** если слот `k - 1` ещё `pending` либо отправлен менее `repeat_hours` назад (`now < last_overdue_sent_at + repeat_hours`), слот `k` не создаётся; если при первом включении несколько слотов уже в прошлом, планируется ровно один ближайший `k` со `scheduled_at = now`.
  2. `NoticeRow` (`notice.rs`): добавить `d.batched`, `i.priority`, `i.reminder_mode`, `i.reminder_offsets`, `i.remind_at`, `has_active_snooze` (`EXISTS(... s.user_id = d.user_id AND s.item_id = d.item_id AND s.kind = 'snooze' AND s.status = 'pending' AND s.origin_key = snooze_origin(...))`), `last_snooze_sent_at` и `last_overdue_sent_at` (из `COALESCE(o.sent_at, o.created_at, GREATEST(s.created_at, s.scheduled_at))`, с фильтром `s.occurrence_key LIKE base || '#overdue:%' AND s.id <> d.id` для `last_overdue_sent_at`).
     - `item_valid()`: для `at:<ts>` проверяет `item_remind_at == Some(ts)` (разрешая отсутствие `due_at`/`due_date`); для остальных — прежнюю проверку срока.
     - `in_window()`: для `at:<ts>` **сразу возвращает `true`** (чтобы разовое `remind_at` на вседневном элементе с `due_date` в другой день не отменялось!); для `#d1` разрешает `due_date == today + 1` (и `today` для `deferred`); для вседневного `#overdue:` разрешает `due_date < today`.
     - `reminder_stale()`: проверяет `reminder_mode == Mute` **до** ветки `if self.is_snooze()` (чтобы `Mute` отменял и ожидающие `snooze`); отменяет `pending`-напоминание при выбывании смещения, падении приоритета ниже порога (для `Default` или `#overdue:`), смене/снятии `remind_at`, выключении `all_day_eve_enabled` для `#d1` (без `Custom >= 1440`), а для `#overdue:<k>` — при `!overdue_repeat_enabled`, `k > overdue_repeat_max` или `has_active_snooze`.
     - `digest_stale()`: ветвится по `DigestKind` (`Morning` → `!digest_enabled`, `Evening` → `!evening_digest_enabled`, `Manual` → `false`).
  3. `reminder_intended` (`scheduler.rs`) и `digest_intended` (`digest.rs`): `reminder_intended` парсит структурированный и legacy-ключ, а для `#overdue:<k>` учитывает `max(base_slot, last_snooze_sent_at + repeat_hours, last_overdue_sent_at + repeat_hours)` (чтобы `reschedule_pending` никогда не откатывал cooldown/catch-up назад!); `digest_intended` выбирает `digest_time` для `Morning` и `evening_digest_time` для `Evening`.
  4. `notice_sync::occurrence_matches` (`notice_sync.rs`): для `at:` возвращает `true` (выборка уже `>= outbox_created_at`), для остальных сравнивает префикс до `#`.
  5. `replace_previous_reminders` (`notifications.rs`): без смены логики заменяет прежнее одиночное `reminder` в окне 47 ч для `(user_id, item_id)`.

**Заголовки напоминаний (`scheduler.rs`, `notify/mod.rs`, `notice_sync.rs`, `ru.rs`):**
- В `src/telegram/ru.rs` добавляется форматтер `lead_time_label(minutes: u16) -> String` (дни/часы/минуты: `15 мин`, `1 ч`, `3 ч`, `1 дн`, `3 дн`, `7 дн`).
- Заголовки: `NotificationKind::Snooze` и timed-напоминание с `due_at <= now` сохраняют «⏰ Пора»; timed offset с `due_at > now` → «⏰ Через `<lead_time_label>`»; `#d0` → «⏰ Сегодня»; `#d1` → «⏰ Завтра»; `at:` → «⏰ Напоминание»; `#overdue:` → «⏰ Просрочено».

**Тихие часы, `urgent_bypass_quiet_hours` и двухфазный `src/jobs/release.rs`:**
- Предикат `NoticeRow::bypasses_quiet_hours(&self, settings: &NotificationSettings) -> bool`:
  `settings.urgent_bypass_quiet_hours && self.item_priority == Some(ItemPriority::Urgent) && matches!(self.kind, Reminder | Snooze | Assignment) && !(self.kind == Assignment && self.batched)` (срочный `Snooze`, включая групповой, тоже обходит тихие часы при включённой опции).
- В `delivery.rs`:
  - `reschedule_if_changed` (`L107-112`) обновляет `deferred = $3` (а не `deferred OR $3`) и в `WHERE` использует `deferred IS DISTINCT FROM $3` (вместо `($3 AND NOT deferred)`, чтобы сброс `deferred = false` работал даже при `scheduled_at == base`), а `reschedule_pending` (`L86`) не пропускает `row.deferred`, когда `row.bypasses_quiet_hours(&settings)` стал `true` — снимает `deferred = false` и возвращает базовый срок (при повышении приоритета задачи до `Urgent`);
  - `ready_target` и `postpone_for_quiet` пропускают перенос в тихие часы при `bypasses_quiet_hours == true`.
- В `batch.rs` для `ReleaseMode::UrgentBypass`:
  - разделяет ветки `ReleaseMode::Manual` во всех 3 точках: `deferred_row_sql` (`L94-103`), `restore_snooze_time` (`L223-230`, выполняемый **после** фильтрации `row.bypasses_quiet_hours(&settings)` — так срочный `snooze` с `at > now` возвращает собственный срок с `deferred = false` и не уходит раньше времени!) и ветка `candidates.len() == 1 → PreparedBatch::Single` (`L277-285`);
  - в `commit_release` (`L523`) **не** вызывает `digest::release_deferred`.
- **Общий двухфазный сервис `src/jobs/release.rs` и единый порядок блокировок:**
  - Во всех путях изменения настроек (Telegram `settings::{set_timezone, update_notifications}`, `forms/actions::{set_lead, set_time}` и HTTP `PATCH /api/v1/members/{id}/notifications`) соблюдается строгий порядок блокировок: сначала **`delivery::recipient_lock(tx, user_id)`**, затем **`users FOR UPDATE`** — полностью исключает AB/BA deadlock бот ↔ HTTP.
  - Двухфазный API `prepare_settings_reconcile(tx, user_id, &before, &after, now)` + `commit_settings_reconcile(...)` позволяет боту вызывать `ctx.present(screen)` **между** `prepare` и `commit` (сохраняя порядок сообщений в чате и счётчик `N` для баннера), а HTTP `PATCH` вызывает обёртку `reconcile_settings_change` (prepare + commit).
  - **Матрица переходов по диффу `(before, after)`:**
    - правки, не затрагивающие тихие часы, часовой пояс и `urgent_bypass_quiet_hours` (например, `digest_skip_empty`) → `NoOp` (не ускоряют отложенное);
    - тихие часы / часовой пояс изменились и сейчас по `after` уже **не тихо** → один `ReleaseMode::Manual` выпуск (даже если одновременно включили `urgent_bypass_quiet_hours` — дубля сообщений не будет);
    - сейчас по `after` **всё ещё тихо**: если `urgent_bypass_quiet_hours` перешёл `false → true` — сначала `ReleaseMode::UrgentBypass`, затем (если менялись границы тихих часов или TZ) перенос оставшихся `deferred` на новый `quiet_end`.
  - В `settings::release_banner` для `ReleaseTrigger::UrgentBypass` при `N > 0` показывается баннер «Срочные обходят тихие часы — накопилось N уведомлений» (при `N == 0` баннера нет).

**Защита `retention.rs`:**
- Для `notification_deliveries` с `kind = 'reminder'` вводится `reminder_cutoff = outbox_cutoff.min(now - Duration::days(9))` (`> 7` дней макс. горизонта).
- Дополнительно строки не удаляются при явном условии со скобками:
  `d.kind = 'reminder' AND (d.occurrence_key LIKE 'at:%' OR d.occurrence_key LIKE '%#overdue:%') AND EXISTS (SELECT 1 FROM items i JOIN lists l ON l.id = i.list_id WHERE i.id = d.item_id AND i.deleted_at IS NULL AND ((l.kind = 'tasks' AND i.status = 'open') OR (l.kind = 'events' AND d.occurrence_key LIKE 'at:%' AND ((i.due_at IS NOT NULL AND COALESCE(i.end_at, i.due_at + interval '1 hour') > $now) OR (i.due_date IS NOT NULL AND COALESCE(i.end_date, i.due_date) >= ($now - interval '1 day')::date)))))` — так открытые задачи не перепланируют `at:`/`#overdue:`, а завершившиеся события со временем очищаются.

### 4. Сводки (`digest.rs`, `digest_sync.rs`, `items/find.rs`, `saved_views`)

- `DigestKind::{Morning, Evening, Manual}` определяется из `occurrence_key` (`digest:YYYY-MM-DD`, `#evening`, `#manual:<ms>`).
- `digest::plan` планирует утреннюю при `settings.digest_enabled` и вечернюю при `settings.evening_digest_enabled` независимо друг от друга (выключение утренней не отключает вечернюю).
- В `DigestView` (`notify/mod.rs:258`) хранятся:
  - `day: NaiveDate` — локальная дата доставки (передаётся в `ru::date_label`);
  - `target_day: NaiveDate` — `day` для утренней/ручной, `day + 1` для вечерней (передаётся в `digest_due_label` и `snapshot_event_when` для сокращения до `HH:MM`/`весь день` и заголовка);
  - `saved_view: Option<(Uuid, String)>` — имя и ID вида (разрешается до синхронного `digest_ui`).
- **Утренняя и ручная сводка с `saved_view_id`:**
  - В `DigestViewPicker` скрываются, а в `PATCH /api/v1/members/{id}/notifications` отклоняются с `422` виды, чей `FilterSpec` несовместим с открытыми задачами/событиями (`status == Done`, `list_kind == Some(Shopping | Checklist)` или `list_id` указывает на список `Shopping | Checklist`).
  - При сборке проверяется видимость через `saved_views::get_visible(conn, household_id, view_id, Some(user_id))`. При `NotFound` — мягкий откат к стандартной сводке (`digest_view_id = NULL`).
  - Выборка выполняется новой функцией репозитория внутри `src/storage/repositories/items/find.rs` (`list_for_digest_view`) поверх внутренних `FilterContext`/`push_candidates_cte`/`push_from_and_where` **без `LIMIT 20`** (как `digest::content()`, чтобы `visible.len() > MAX_LINES` корректно включал «…и ещё N» и кнопку «Показать ещё»!), принудительно выставляя `spec.status = StatusQuery::Open`, `l.kind IN ('tasks', 'events')` и `l.kind <> 'events' OR push_event_not_past(...)` (чтобы при `due == None` не попадали старые прошедшие события!).
  - В `digest_items` (без смены JSON-схемы `0032`) события пишутся как `DigestSection::Event`, просроченные задачи — `Overdue`, остальные — `Today`, а в `notification_deliveries.digest_view_id` сохраняется `Some(view_id)`.
  - При `saved_view.is_some()` `digest_view` не накладывает `DigestScope::Mine`, `digest_open_label` использует логику меток `DigestScope::All` (чтобы `👤 <Имя>` не скрывалось на семейном виде), шапка дополняется `· <Имя вида>`, а `digest_ui` выводит строки вида единым списком в порядке сортировки вида (без дробления чередующимися заголовками «Сегодня» / «Просрочено»).
  - Кнопка «Показать ещё» (`notify/mod.rs:516-545`): для сводки с `digest_view_id = Some(id)` использует динамический callback `Action::DigestMore { view_id: id, fallback: Box<Screen> }`, который при нажатии проверяет `saved_views::get_visible` и открывает `Screen::SavedView { view_id: id, page: 0 }` либо `fallback` (`Agenda`/`Mine`/`List`) без экрана «Вид не найден», даже если вид удалили до срабатывания `digest_sync`.
- **Вечерняя сводка (`digest:YYYY-MM-DD#evening`):**
  - Заголовок `🌙 На завтра · <дата target_day>`, секция `"Завтра"` (задачи и события на `target_day = day + 1`, события по перекрытию дня) + секция `"Просрочено"` (открытые задачи с `due_at < now || due_date < day`, без сегодняшних вседневных!). Пустой текст при `skip_empty == false` — «На завтра задач нет.».
  - Учитывает `digest_scope` и `digest_skip_empty`, **не** использует `digest_view_id` (`digest_message` всегда записывает `digest_view_id = NULL` для `Evening`).
  - В `digest::cancel_deferred_on_same_day` отложенные сводки отменяются раздельно по своему виду (`Morning` vs `Evening`). В чате утренняя, вечерняя и ручная сводка делят единый слот (новая доставленная сводка заменяет предыдущую за 47 ч).
- **`digest_skip_empty` и фикс `digest_sync`:**
  - Если у запланированной утренней или вечерней сводки при `digest_skip_empty == true` `tasks == 0 && events == 0` (независимо от покупок), доставка помечается `status = 'sent', outbox_seq = NULL, dismissed_at = now` **до** `replace_previous`.
  - В [`digest_sync.rs:74-79`](file:///home/stellalupus/work_home/tasklerq/src/jobs/digest_sync.rs#L74-L79) условие `CANDIDATE_WHERE` исправляется на `(newer.status = 'pending' OR (newer.status = 'sent' AND newer.outbox_seq IS NOT NULL))`.
  - Ручная «☀️ Сводка» (`#manual:`) всегда игнорирует `digest_skip_empty`.

### 5. Telegram UI, Snooze, Редактор, REST API v1 и `admin::export`

**Snooze (`model.rs`, `notify/{mod,batch}.rs`, `scheduler.rs`, `notice_sync.rs`):**
- `SnoozeUntil`: `FifteenMinutes`, `OneHour`, `ThreeHours`, `TomorrowMorning`.
- В напоминании о задаче — **3 ряда** по 1–3 кнопки (`MAX_BUTTONS_PER_ROW = 3`): `[✓ Выполнено] [Открыть] [🗑 Убрать]`, `[😴 15 мин] [😴 1 ч] [😴 3 ч]`, `[📅 Завтра в <all_day_time>]`. Все 4 кнопки snooze проверяют актуальную версию задачи; на задаче с `reminder_mode == Mute` `notify::snooze` отклоняет snooze и перерисовывает уведомление.
- Удаляется хардкод `MORNING = (9, 0)` и `"09:00"`: пользовательский `all_day_time` прокидывается во все вызовы `reminder_ui` (`scheduler.rs:495`, `notice_sync.rs:529`, `notify/mod.rs:782`) и `snooze_time` (`notify/mod.rs:1140,1236`, `batch.rs:644`). В уведомлениях о событиях все 4 кнопки snooze запрещены.

**Подэкраны настроек уведомлений (`settings.rs`, `model.rs`, `screens.rs`, `routing.rs`, `forms/{actions,view}.rs`):**
- `Screen::Notifications` (глубина 3) остаётся компактным (4 блока через `<hr/>`: «Напоминания о сроках», «Сводки», «О назначениях», «Тихие часы` — статус, «Вкл»/«Выкл» и кнопка входа в подэкран, когда блок включён):
  - Глубина 4: `Screen::ReminderSettings` (порог приоритета, время вседневных `TimeField::AllDay`, «Накануне» + `TimeField::AllDayEve`, входы в смещения задач/событий и просрочку), `Screen::DigestSettings` (утренняя: вкл/выкл, `TimeField::Digest`, состав `Все/Мои`, `Пропускать пустую`, выбор вида → `Screen::DigestViewPicker`; вечерняя: вкл/выкл, `TimeField::EveningDigest`), `Screen::QuietSettings` (вкл/выкл, `TimeField::QuietStart`/`QuietEnd`, «🚨 Срочные обходят тихие часы» → `ReleaseTrigger::UrgentBypass`).
  - Глубина 5: `Screen::ReminderOffsets { target: Tasks | Events }` (переключение до 3 пресетов `5м / 15м / 30м / 1ч / 3ч / 1д / 3д / 7д`, ручной ввод через `Form::Lead { target }`, кнопка «Как у задач» для `Events`), `Screen::OverdueSettings` (вкл/выкл, интервал `4 ч / 12 ч / 24 ч`, макс. `1 / 2 / 3`, мин. приоритет), `Screen::DigestViewPicker { page }` (только совместимые видимые виды + «Стандартная сводка»).
- `Form::Lead` расширяется `#[serde(default)] target: ReminderOffsetTarget` (`Tasks` по умолчанию для совместимости старых `conversation_states`): принимает `5..=10080`, добавляет смещение к списку цели (если уже 3 и нового значения нет — inline-ошибка «Сначала уберите одно из трёх смещений») и возвращает на `Screen::ReminderOffsets { target }`. `Form::Time` возвращает в соответствующий подэкран (`ReminderSettings` / `DigestSettings` / `QuietSettings`). Существующий `Screen::LeadTime` сохраняется как алиас для открытых сессий. Все 6 новых `Screen` добавляются в `depth()`/`parents()`/`crumb()` и `TextRoute::General` (`routing.rs`) + `every_screen_hint_matches_the_text_route`.

**Карточка и единый редактор (`card.rs`, `forms/{mod,actions,view,state,editor}.rs`):**
- В `card.rs` на карточке **задачи** и карточке **события** добавляется строка `🔔 Напоминания: …` (при `Mute`, `Custom` или `remind_at`).
- В `editor.rs` для `Tasks` и `Events` (скрыто при `editor.is_draft_item()`) добавляются `Step::Reminder` (`EditorField::Reminder`) и текстовый шаг `Step::RemindAtText` (с `expects_text() == true` в `routing.rs:71-79`):
  - Выбор режима (`По настройкам` / `Без напоминаний` / `Свои пороги` до 3 пресетов; попытка применить/сохранить `Custom` с пустым списком → inline-пояснение);
  - Ввод/снятие `remind_at` (при вводе даты без времени, напр. «завтра», подставляется пользовательский `all_day_time` и сразу показывается в редакторе; время в прошлом `<= now` отклоняется с подсказкой; при `Mute` кнопка `remind_at` скрыта и поле очищается);
  - Полная поддержка `ItemSnapshot` (`#[serde(default)]`), `merge()` при конфликте версий и сброс всех 3 полей в `switch_list` при переходе на `Shopping`/`Checklist`.

**REST API v1 (`src/http/api/members.rs`, `items.rs`, `dto.rs`, `mod.rs`) и `admin::export`:**
- `GET /api/v1/members/{id}/notifications` (`AuthContext` + `require_read` до path, `Path<String>` + `parse_uuid` → `422`, чужой/удалённый `{id}` → `404`): возвращает нормализованный `NotificationSettings` (`task_reminder_offsets` = `effective_task_offsets()`, `event_reminder_offsets` = `[]` при наследовании).
- `PATCH /api/v1/members/{id}/notifications` (`WriteAuth`, `Path<String>` + `parse_uuid`, `ApiJson<UpdateMemberNotificationsRequest>` с `#[serde(deny_unknown_fields)]` и строгими input-enum, `state.now()`):
  - Строгий порядок проверок: (1) `WriteAuth` (`403`), (2) `parse_uuid` (`422`), (3) `ApiJson` (`422`), (4) наличие активного участника в household (`404`), (5) видимость и совместимость `digest_view_id` через `saved_views::get_visible(..., Some(member_id))` (`422`), валидация диапазонов и отсутствие конфликта `lead_minutes` vs `task_reminder_offsets` (`422`).
  - Транзакция: `delivery::recipient_lock` → `users::update_member_notifications` (без требования `actor_user_id`) → `jobs::release::reconcile_settings_change` → `200 OK` с нормализованным `NotificationSettings`.
- `POST /api/v1/lists/{id}/items` и `PATCH /api/v1/items/{id}`: опциональные `reminder_mode`, `reminder_offsets`, `remind_at` со строгим разбором enum во входных DTO (в `ItemResponse` и `GET /api/v1/snapshot` — через `#[serde(flatten)] pub item: Item`).
- `src/admin/mod.rs`: `ExportItem` и `ExportMember.settings` автоматически включают новые поля; в `reminders_for` (`L827-833`) добавляется `AND item_id IS NOT NULL`.

## Risks / Trade-offs

- **Масштаб изменений в одном PR (`1B`):** change затрагивает планировщик, сводки, retention, миграцию `0033`, Telegram UI и REST API. Минимизируем риск строгой декомпозицией задач и сохранением обратной совместимости старых ключей/DTO.
- **Смена поведения `urgent_tasks_do_not_bypass_quiet_hours` и `MORNING = (9, 0)` в существующих тестах:** дефолт `urgent_bypass_quiet_hours = false` сохраняет обратную совместимость по умолчанию; дефолт `all_day_time = "09:00"` сохраняет прежнюю подпись «Завтра в 09:00» у пользователей с дефолтными настройками.
- **Ограничение 47 ч на замену старого напоминания в Telegram:** при смещениях `7 дней` и `1 час` семидневное сообщение старше 48 ч Telegram удалить не позволяет — оно остаётся в чате без ошибки, а смещения в пределах 47 ч заменяют друг друга чисто.
- **Отсутствие `wake_outbox` в `AppState` при HTTP `PATCH`:** ручной выпуск из HTTP API кладёт сообщения в `outbox` в той же транзакции; outbox-воркер поллит таблицу каждые 500 мс.
