# Proposal

## Why

После появления расширенных фильтров и сохранённых видов (`0024-filters-saved-views`) пользователь может быстро отобрать просроченные задачи, задачи по тегу или общие задачи без исполнителя, но обрабатывать их всё ещё приходится по одной карточке. Массовые операции закрывают второй трек `v0.4` (`docs/roadmap.md`), опираясь на общий `FilterContext` / `push_from_and_where` из `0024`, и позволяют переносить, назначать, завершать и удалять до 100 элементов за одно действие с 10-минутным откатом и защитой от спама уведомлений.

## What Changes

**Доменная модель и движок массовых операций (`MAX_BULK_ITEMS = 100`)**
- В `src/storage/repositories/items/find.rs` поверх существующего `FilterContext` и `push_from_and_where` добавляется третья проекция `items::matching_ids` (`ORDER BY i.id ASC LIMIT (MAX_BULK_ITEMS + 1)`) для точного обнаружения переполнения без выгрузки лишних UUID и гидрации.
- Поддерживаются 5 массовых операций:
  - `reschedule` — перенос срока (пресеты `today`, `tomorrow`, `next_week` по формуле карточки `current.max(today) + 7 дней`, `clear`, а в REST API также явные `due_at`/`due_date`) с `DueChange::KeepSeries` для всех не-`clear` переносов (сохраняя якорь серии у задач и событий), сохранением времени суток для `Timed`-элементов, сдвигом `end_*` у событий и явным пропуском покупок/чек-листов, выполненных задач, а при `clear` — событий и повторяющихся серий;
  - `move_list` — перенос в другой видимый список того же `ListKind`;
  - `assign` — назначение активному участнику или снятие исполнителя в общую задачу (с пропуском `Shopping`/`Checklist` и `Done`);
  - `delete` — мягкое удаление с проверкой видимости списка (`!is_archived`) и прав `member` (чужие задачи с `created_by_user_id != Some(member.id)` пропускаются с причиной `forbidden`);
  - `complete` — завершение открытых элементов с пропуском `Events`, `Done` и архивных списков.
- Политика выполнения — **транзакционный partial apply**: глобальные ошибки цели/параметров (архивный/чужой целевой список, неактивный `assignee_user_id`/`user_id`, пустая цель, `> 100` элементов, чужой `personal`-вид → `404`) отклоняются до старта; поэлементные несовместимости возвращаются в `skipped[{ item_id, reason }]`, а остальные элементы применяются в одной транзакции БД с обязательной дедупликацией и сортировкой `item_ids` по возрастанию UUID до `FOR UPDATE OF i` (исключение deadlock на `items` и `lists`).

**Аддитивная миграция `0031_bulk_operations.sql` и батчевый Undo (10 минут)**
- Добавляется строго аддитивная таблица `bulk_operations` (`id`, `household_id`, `actor_user_id`, `actor_type`, `operation`, `entries jsonb` из пар `{ item_id, event_id }` только для применённых элементов, `created_at`, `undone_at`) с сохранением совместимости отката на прежние образы с миграциями `0001..0030` (`MIGRATOR.set_ignore_missing(true)`), очисткой в `src/jobs/retention.rs` и без включения в `admin::export`.
- Откат в пределах `UNDO_WINDOW_MINUTES = 10` проверяет `household_id` (`404`), права `can_undo` (`403` в домене/Telegram для чужого `member`), повторный откат (`409` с `error.details.reason = "already_undone"`) и истечение окна (`409` с `error.details.reason = "undo_window_expired"`). Откатываются только элементы, у которых последнее событие совпадает с `event_id` и `after.version == current.version` (с узким исключением для `members::detach` на уже удалённых строках); при одиночном откате элемента до батчевого undo возвращается `skipped: already_undone`, при прочих правках — `modified_after`. Если исходный список архивирован/удалён — элемент пропускается (`list_unavailable`); если прежний исполнитель удалён — `assignee_user_id` восстанавливается как `NULL`. Поле `undone_at` ставится только при `undone_count > 0`.

**Сводное уведомление при массовом назначении и его откате (без новой миграции БД)**
- В `notifications::notify_assignment` добавляется флаг `batched: bool`, который выставляется в `true` как при массовом `assign`, так и при батчевом `undo` (при восстановлении `assignee_user_id`), чтобы вместо N одиночных сообщений получатель получал одно постраничное сводное уведомление через существующий `notification_batches` (1 элемент уходит обычным одиночным уведомлением; для `Done` и удалённых элементов уведомления не создаются).
- В `BatchDelivery` / `notifications::batch_deliveries` и `BatchCandidate` добавляется `deferred`, а `notify::batch::batch_ui` / `render_batch` показывают контекстный заголовок `👤 Назначено: N …` и скрывают общую кнопку `😴 Отложить все на час` строго когда все доставки в батче — не-`deferred` назначения (`!any_deferred && all_assignment`), сохраняя прежний заголовок и кнопки тихих часов для отложенных тихими часами и группового snooze.

**Telegram UI: режим массового выбора `Form::BulkSelect`**
- Кнопка `[☑️ Выбрать]` добавляется при наличии элементов на экраны `0024` (`Screen::BuiltInView`, `Screen::SavedView` — отдельным рядом выше `[🎛 Изменить] [🗑 Удалить]`, `Screen::Results`) и канонические экраны задач (`Screen::List` вида `Tasks` при `!open.is_empty()` и `Screen::Mine`), но **не** на списки покупок/чек-листов (`Shopping`/`Checklist`).
- Состояние выбора хранится в `Form::BulkSelect` (`conversation_states`, TTL 15 минут продлевается на каждый клик), а не в `Screen`/`Action`. Строки выбора рендерятся одной полноширинной кнопкой `[☐/☑ Название · ...]` (`PAGE_SIZE = 8`), с кнопками `[☑️ Страницу]`, `[☑️ Все (N)]`, `[✖ Сброс]` (с жёстким лимитом `<= 100` элементов и при ручном выборе) и панелью действий (`📅 Срок`, `📋 В список`, `👤 Назначить`, `✓ Выполнено`, `🗑 Удалить`), скрытой при 0 выбранных.
- В массовом `reschedule` доступны пресеты «Сегодня / Завтра / +1 неделя / Без срока». Удаление всегда требует подтверждения (с предупреждением о сериях). После применения пользователь возвращается на исходный экран (или `Screen::Menu`, если исходный экран удалён/архивирован, без отката `SAVEPOINT`) с баннером итога и кнопкой `[↩️ Отменить]` (`Ctx::banner_with`).
- Свободный текст в активном `Form::BulkSelect` блокируется без запуска разбора с баннером `«Сначала завершите или отмените выбор»`.

**REST API v1 (`POST /api/v1/items/bulk` и `POST /api/v1/items/bulk/{id}/undo`)**
- Оба эндпоинта используют `WriteAuth` (`ha:write` до разбора тела), `state.now()`, JSON-конверт ошибок (`ApiJson` / `OptionalApiJson`), `Path<String>` + `parse_uuid` и опциональную атрибуцию `actor_user_id`/`source` (по конвенциям `0023`/`0024`).
- `POST /api/v1/items/bulk` принимает ровно одну цель (`item_ids` 1–100 | `filter` | `view_id` + опциональный `user_id` с проверкой `ensure_active_member` для всех 3 целей и `404` на чужой `personal`-вид до `mine` `422`), тегированный объект `operation` и опциональный `dry_run: bool`.

## Non-goals

- Режим `☑️ Выбрать` на списках покупок и чек-листов (`ListKind::Shopping`, `ListKind::Checklist`, где строки уже используют `☐`/`☑` для отметки покупки и есть `🧹 Очистить`).
- Исправление прав `member` в существующем `shopping::clear_do` (отдельная задача вне `0025`).
- Ручной текстовый ввод произвольной даты/времени в массовом `reschedule` в Telegram (в боте только 4 пресета; произвольные `due_at`/`due_date` доступны в REST API).
- Заголовок `Idempotency-Key` на `POST /api/v1/items/bulk` (как отложено для `POST /api/v1/lists/{id}/items` в `0023`).
- Категории покупок (`0026`), гибкие напоминания и пороги (`0027`), импорт JSON.
- Изменения контракта LLM `capture-v4`, модели `Capture-0.8B`, Python-компонента `tasklerq-ha`, веб-/мобильного UI, CalDAV, групповых чатов, SaaS и HA add-on.

## Capabilities

### New Capabilities

<!-- Новых capability не вводится: требования распределены по существующим доменным спецификациям. -->

### Modified Capabilities

- `task-management`: обновление «Окно отмены удаления» (добавление `POST /api/v1/items/bulk/{id}/undo` и отмены массового удаления в Telegram) и новые требования «Массовые операции над элементами», «Отмена массовой операции» и «REST API массовых операций».
- `telegram-rich-ui`: обновление «Маршрутизация текста по экрану» (блокировка текста в `Form::BulkSelect`) и новое требование «Режим массового выбора и действий».
- `notifications-reminders`: новое требование «Сводное уведомление при массовом назначении» (батчинг в `assign` и `bulk undo`, контекстный заголовок и скрытие `Отложить все на час` при `!any_deferred && all_assignment`).

*(Примечание: для `identity-sharing`, `admin-console` и `home-assistant-bridge` дельта-спеки не требуются — `bulk_operations` не входит в `admin::export`, не меняет правила членства и сохраняет обратную совместимость `tasklerq-ha`.)*

## Impact

- Миграции БД: `migrations/0031_bulk_operations.sql` (строго аддитивная, совместима с откатом на схемы `0001..0030`).
- Домен: `src/domain/bulk.rs` (новый модуль: `MAX_BULK_ITEMS = 100`, `BulkTarget`, `BulkOperation`, `BulkReschedule`, `BulkSkipReason`, `BulkResult`, `BulkUndoResult`, `BulkEntry`), `src/domain/mod.rs`.
- Хранилище и фоновые задачи: `src/storage/repositories/items/find.rs` (`matching_ids`), `src/storage/repositories/items/mod.rs`, `src/storage/repositories/items/write.rs` (`batched_assignment` и возврат `event_id`), `src/storage/repositories/items/lifecycle.rs` (возврат `event_id` и отдельный хелпер `restore_from_snapshot`), новый `src/storage/repositories/bulk.rs`, `src/storage/repositories/mod.rs`, `src/storage/repositories/notifications.rs` (`batched` в `AssignmentNotice`, `d.deferred` в `BatchDelivery`/`batch_deliveries`), `src/jobs/batch.rs` (`BatchCandidate.deferred` и `BatchHeading`), `src/jobs/retention.rs` (очистка старых `bulk_operations`).
- HTTP API: `src/http/api/mod.rs` (регистрация `/items/bulk` и `/items/bulk/{id}/undo`), `src/http/api/items.rs` (`pub(super) fn resolve_item_actor`), новый `src/http/api/bulk.rs`, `src/http/api/dto.rs`.
- Telegram UI: `src/telegram/bot/model.rs` (`Form::BulkSelect`, `BulkStep`, `BulkSource`, `BulkAct`, `Action::BulkStart`, `Action::Bulk`, `Action::BulkUndo`), новый `src/telegram/bot/bulk.rs`, `src/telegram/bot/screens.rs`, `src/telegram/bot/views.rs`, `src/telegram/bot/forms/{mod,actions,view}.rs`, `src/telegram/bot/routing.rs`, `src/telegram/bot/mod.rs`, `src/telegram/bot/notify/batch.rs`, `src/telegram/ru.rs`.
- Тесты: `tests/integration/main.rs` (`mod bulk;`, `mod telegram_bulk;`), `tests/integration/migrations.rs` (`copy_migrations_through(30, &dir)`), новые `tests/integration/bulk.rs` и `tests/integration/telegram_bulk.rs`, unit-тесты `BulkOperation`/`TextRoute`/`batch_ui`.
- Документация: `docs/ha-api.md` (раздел `/api/v1/items/bulk` и `/undo`), `docs/telegram-ux.md` (режим `☑️ Выбрать`), `docs/domain-model.md` (`bulk_operations`).
