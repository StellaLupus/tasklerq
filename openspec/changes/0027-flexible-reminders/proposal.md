# Proposal

## Why

В Tasklerq сейчас напоминания работают по единому шаблону: один фиксированный `lead_minutes` (5–1440 мин) одинаково для задач и событий, нет фильтра по приоритету, нет обхода тихих часов даже для срочных задач (явно отложенного после MVP), нет повторных напоминаний по просроченным задачам, нет индивидуального отключения или точного `remind_at` на отдельной задаче, утренняя сводка всегда приходит даже в пустой день и не связана с сохранёнными видами (`0024`), нет вечерней сводки на завтра, а `snooze` ограничен 1 часом и хардкодом «Завтра в 09:00». Трек `0027` закрывает финальный блок удобства `v0.4` («Настройка порогов и более гибкие напоминания», `docs/roadmap.md`), не меняя контракт LLM `capture-v4` и Python-код `tasklerq-ha`.

## What Changes

**Блок 1 — Пороги по приоритету, обход тихих часов для `urgent` и пропуск пустой сводки (`users.settings["notifications"]`)**
- Добавляется настройка минимального приоритета задач для напоминаний (`reminder_min_priority`: `all | normal | high | urgent`, по умолчанию `all`; события приоритета не имеют и порогом не отсекаются; глобальный переключатель `reminders_enabled = false` отключает все напоминания пользователя).
- Добавляется опция `urgent_bypass_quiet_hours` (по умолчанию `false`): срочные (`ItemPriority::Urgent`) напоминания (`reminder`), `snooze` и одиночные уведомления о назначении (`assignment` с `batched = false`) доставляются без задержки тихими часами; сводки и массовые назначения `0025` (`batched = true`) ночью не будят. Включение опции (из Telegram или через HTTP API) немедленно выпускает уже отложенные срочные доставки через выделенный режим `ReleaseMode::UrgentBypass` (с сохранением срока у будущих срочных `snooze` и без выпуска сводок).
- Добавляется опция `digest_skip_empty` (по умолчанию `false`): запланированная утренняя/вечерняя сводка не отправляется (и не удаляет предыдущую сводку в чате), если `задач == 0 && событий == 0` (даже при открытых покупках). Ручная кнопка «☀️ Сводка» всегда игнорирует `digest_skip_empty`.

**Блок 2 — Гибкое расписание напоминаний (до 3 порогов, горизонт до 7 дней) и расширенный `snooze`**
- Пользователь может задавать до **3 смещений** (в минутах, `5..=10080`, т.е. до 7 дней) раздельно для задач (`task_reminder_offsets`) и для событий (`event_reminder_offsets`, пустой массив `[]` наследует смещения задач), а также опциональное напоминание накануне для вседневных задач и событий (`all_day_eve_enabled`, `all_day_eve_time`, по умолчанию `20:00`).
- Старое поле `lead_minutes` всегда поддерживается в допустимом старым образом диапазоне `5..=1440` (синхронизируется при сохранении из `task_reminder_offsets`), чтобы откат на `0026`/`v0.3.2` никогда не сбрасывал `users.settings["notifications"]` в `Default`.
- Новые виды/шаги напоминаний кодируются структурированным `occurrence_key` (`<rfc3339>#m<offset>`, `date:YYYY-MM-DD#d0`, `#d1`, `at:<rfc3339>`, `<base>#overdue:<k>`) без расширения PG enum `notification_kind` (безопасный откат). Поддержка legacy-ключей `0032` сохраняется во всех 5 точках чтения, а при апгрейде `0032→0033` активные/отправленные legacy-строки дедуплицируются без дублей.
- Кнопки `snooze` в напоминаниях о задачах расширяются до 4 вариантов: `😴 15 мин`, `😴 1 ч`, `😴 3 ч`, `📅 Завтра в <all_day_time>` (вместо хардкода `09:00`).
- Минимальный retention `notification_deliveries` для `kind = 'reminder'` увеличивается до `>= 9 дней` (`> 7` дней горизонта); записи `at:%` и `%#overdue:%` для задач защищаются от удаления, пока задача открыта (`status = 'open' AND deleted_at IS NULL`), а `at:%` для событий — пока событие не удалено и ещё не прошло.

**Блок 3 — Индивидуальные напоминания на задаче/событии (аддитивная миграция `0033_flexible_reminders.sql`)**
- В `items` добавляются nullable-колонки `reminder_mode` (`default | mute | custom`), `reminder_offsets` (`INTEGER[]`, `1..=3` элемента `5..=10080` только при `custom`) и `remind_at` (`TIMESTAMPTZ`, разовое напоминание в точное время — работает для `Tasks`, включая задачи **без срока**, и для `Events`; запрещено при `reminder_mode = mute` и на `Shopping`/`Checklist` → `422`; `mute` отменяет и ожидающие `snooze`).
- На повторяющихся задачах/событиях `complete`/автопереход сохраняет `reminder_mode`/`reminder_offsets` и сбрасывает `remind_at = NULL`, а `reopen`/`undo` восстанавливает все 3 поля из снимка `before`.
- В карточке задачи и карточке события отображается строка `🔔 Напоминания` при не-дефолтной настройке; в едином редакторе (`editor.rs`) добавляется шаг `Step::Reminder` + `Step::RemindAtText` (с участием в conflict-merge и сбросом в `switch_list` на `Shopping`/`Checklist`; скрыт в `EditorTarget::DraftItem`, чтобы не менять `capture-v4`).

**Блок 4 — Повторы по просроченным задачам, вечерняя сводка на завтра и привязка сводки к `saved_views` (`0024`)**
- Опциональные повторы по просроченным открытым задачам (`overdue_repeat_enabled`, default `false`; интервал `4 | 12 | 24` ч, default `24`; макс. повторов `1..=3`, default `3`; порог `overdue_min_priority`; отсчёт вседневных от `due_date + 1` в `all_day_time`; защита от catch-up шторма — не более 1 повтора за интервал; подавление активным `snooze` и сдвиг таймера после отработанного `snooze`).
- Опциональная привязка утренней и ручной сводки к сохранённому виду (`digest_view_id`, только виды, совместимые с открытыми `tasks`/`events`): показывает полную выборку открытых задач и не прошедших событий по `FilterSpec` вида (вывод до 20 строк + «…и ещё N» и «Показать ещё» → `Screen::SavedView`); при удалении/недоступности вида мягко деградирует в стандартную сводку. Для rollback-безопасности в `notification_deliveries` добавляется nullable-колонка `digest_view_id UUID` без изменения JSON-формата `digest_items`.
- Опциональная вечерняя сводка на завтра (`evening_digest_enabled`, default `false`, `evening_digest_time`, default `20:00`, ключ `digest:YYYY-MM-DD#evening`): показывает задачи и события на завтра (`day + 1`) и секцию просроченных задач списком (`due_at < now || due_date < day`), учитывает `digest_scope` и `digest_skip_empty` (без `saved_view_id`), разделяет `day` и `target_day` для корректных подписей дат и живёт в общем слоте живой сводки.

**REST API v1 и `admin::export`**
- Добавляются `GET /api/v1/members/{id}/notifications` (`ha:read`) и `PATCH /api/v1/members/{id}/notifications` (`ha:write`, `WriteAuth`, `ApiJson` с `deny_unknown_fields` и строгим разбором enum без `#[serde(other)]`, `Path<String>`+`parse_uuid`, `state.now()`), выполняющие тот же немедленный выпуск отложенных уведомлений через общий двухфазный сервис `jobs::release` под единым порядком блокировок `recipient_lock` → `users FOR UPDATE`.
- Поля `reminder_mode`, `reminder_offsets`, `remind_at` (со строгим разбором enum во входных DTO) добавляются в `POST /api/v1/lists/{id}/items`, `PATCH /api/v1/items/{id}`, `ItemResponse` (включая `GET /api/v1/snapshot`) и `admin::export`; попутно исправляется баг `admin::reminders_for` (`AND item_id IS NOT NULL`).

## Non-goals

- Изменения контракта LLM `capture-v4`, модели `Capture-0.8B` (разбор напоминаний и категорий из текста — в `capture-v5`) и Python-кода `tasklerq-ha`.
- Напоминания для `ListKind::Shopping` и `ListKind::Checklist`.
- Отдельное расписание тихих часов по дням недели (будни/выходные) и геозонные напоминания.
- Пороговые алерты по агрегатам («накопилось ≥ N просроченных задач») — вместо них реализованы контролируемые повторы по просроченным задачам.
- Эксплуатационные пороги (`QUEUE_READY_LAG_SECONDS`, `WEBHOOK_FAILURE_THRESHOLD`, квоты LLM) и импорт JSON.

## Capabilities

### New Capabilities

<!-- Новых capability не вводится: требования распределены по существующим доменным спецификациям. -->

### Modified Capabilities

- `notifications-reminders`: обновление правил напоминаний о сроках и событиях (до 3 порогов до 7 дней, вседневные накануне, пороги приоритета), дедупликации/повторений (вкл. сброс/возврат `remind_at` и совместимость legacy-ключей), утренней и ручной сводки (`skip_empty`, `saved_view_id`, состав, шапка, «Показать ещё» → `Screen::SavedView`), действий `snooze` (4 варианта с `<all_day_time>`), тихих часов, ручного выпуска и его баннера (`urgent_bypass_quiet_hours`, HTTP API настроек), настроек уведомлений и замены прежнего напоминания; новые требования: «Повторные напоминания по просроченным задачам», «Вечерняя сводка на завтра», «Индивидуальные напоминания на элементе» и «REST API настроек уведомлений участника».
- `telegram-rich-ui`: обновление «Экран настроек уведомлений» (подэкраны настроек напоминаний, просрочки, сводок и тихих часов), «Редактор элемента» и «Редактор события» (шаги `Step::Reminder` + `Step::RemindAtText`, скрыты в `DraftItem`, сброс в `switch_list`), «Карточка задачи» и «Карточка события» (строка «🔔 Напоминания»), «Кнопка сводки» (игнорирование `digest_skip_empty`).
- `task-management`: обновление «Создание задачи» (поддержка `reminder_mode`, `reminder_offsets`, `remind_at`, включая задачи без срока, `422` для не-`tasks`/`events` и при `mute` + `remind_at`).
- `calendar-events`: обновление «Поля события» (поддержка `reminder_mode`, `reminder_offsets`, `remind_at` у событий и сброс `remind_at` при автопереходе).
- `deployment-operations`: обновление «Резервное копирование и retention» (хранение `sent`/`cancelled` напоминаний минимум `>= 9` дней, защита `at:` / `#overdue:` для открытых задач и `at:` для не прошедших событий).
- `admin-console`: обновление «Выгрузка household в консоли» (экспорт новых полей напоминаний `items[]` и `members[].settings`, исправление фильтра `item_id IS NOT NULL` в `reminders_for`).

## Impact

- Миграции БД: `migrations/0033_flexible_reminders.sql` (строго аддитивная, PG 15+, безопасный откат на `0001..0032`).
- Домен и валидация: `src/domain/models.rs` (`Ord`/`PartialOrd` для `ItemPriority`, `ItemReminderMode`, поля `Item`/`NewItem`/`ItemPatch`), `src/domain/settings.rs` (`ReminderMinPriority`, расширение `NotificationSettings`, `NotificationSettingsUpdate`, синхронизация `lead_minutes` в `5..=1440`), `src/domain/validation.rs` (`ValidatedItem`, `validate_fields_for_kind`).
- Хранилище: `src/storage/repositories/items/{row,find,write,lifecycle}.rs`, `src/storage/repositories/users.rs` (`update_member_notifications`), `src/storage/repositories/notifications.rs`, `src/admin/mod.rs` (фикс `reminders_for`).
- Планировщик и фоновые задачи: новый `src/jobs/release.rs` (двухфазный `prepare`/`commit` и обёртка `reconcile_settings_change`), `src/jobs/{keys,scheduler,notice,notice_sync,quiet,delivery,batch,digest,digest_sync,retention,domain}.rs`.
- HTTP API: новый `src/http/api/members.rs` (`GET/PATCH /api/v1/members/{id}/notifications`), `src/http/api/{mod,dto,items}.rs` (строгие input-enum без `#[serde(other)]`).
- Telegram UI: `src/telegram/bot/{model,settings,screens,routing,card}.rs`, `src/telegram/bot/notify/{mod,batch}.rs`, `src/telegram/bot/forms/{mod,actions,view,state,editor}.rs`, `src/telegram/ru.rs`.
- Тесты: `tests/integration/migrations.rs` (`copy_migrations_through(32, &dir)`), новый `tests/integration/flexible_reminders.rs` + обновление `tests/integration/{main,notifications,notification_actions,notification_batches,notification_manual_release,telegram_screens,api}.rs` и unit-тесты `settings`, `keys`, `validation`, `routing`.
- Документация: `docs/ha-api.md`, `docs/telegram-ux.md`, `docs/domain-model.md`, `docs/deployment.md`.
