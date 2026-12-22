# Design

## Context

Мотивация и границы — в `proposal.md`. Четыре из пяти исправлений используют
существующие колонки без изменений схемы, а для закрытия уведомления о
назначении при снятии исполнителя требуется 4-строчная аддитивная миграция
`0029_notice_unassigned.sql`, расширяющая `CHECK` колонки
`notification_deliveries.closed_reason` (`0026_notice_closed.sql:18-20`).

## Goals / Non-Goals

**Goals:**
- Убирать устаревшие отдельные обычные напоминания по задаче или событию при
  доставке нового напоминания по тому же элементу, сохраняя гарантию «удалить
  старое только после отправки нового».
- Закрывать уведомления «👤 Вам назначили задачу» при снятии исполнителя и
  поддерживать симметричные переходы `assigned ↔ unassigned` и возврат в окне 10
  минут.
- Согласовать выборку и пагинацию «👤 Моих задач» со счётчиком и связать с этим
  экраном кнопку «Показать ещё» сводки «только мои».
- Автоматически выдавать первичный носитель клавиатуры участникам, у которых его
  ещё нет, без дублей при быстрых подряд идущих кликах.

**Non-Goals:**
- Удаление или пересборка сводных сообщений (`notification_batches`) при доставке
  нового напоминания по одному из элементов батча.
- Переписывание имени при переходе `assigned (Маша) → assigned (Катя)`.

## Decisions

### 1. Замена прежних отдельных напоминаний по `(user_id, item_id)` за 47 часов

**Решение:** константа окна `REPLACE_WINDOW_HOURS = 47` (общая с
`src/jobs/digest.rs:774`, с часовым запасом до 48-часового лимита удаления в
Telegram) живёт в слое `src/jobs/` и передаётся в репозиторий готовой отсечкой
`sent_since = now - Duration::hours(REPLACE_WINDOW_HOURS)`. В
`storage::repositories::notifications` добавляется выборка
`replace_previous_reminders(conn, user_id, item_id, exclude_delivery_id,
chat_id, sent_since)`:
- `d.user_id = $1 AND d.item_id = $2 AND d.id <> $3`;
- `d.kind = 'reminder' AND d.status = 'sent' AND d.batch_id IS NULL`;
- `d.dismissed_at IS NULL AND d.closed_at IS NULL`;
- `o.chat_id = $4 AND o.message_id IS NOT NULL AND o.sent_at >= $5`.

Фильтр по виду списка (`tasks` / `events`) намеренно не ставится: перенос времени
начала события решается тем же правилом без лишнего `JOIN lists`.

В транзакции доставки (`replace_previous_reminders` сама ставит `dismissed_at = now`
на найденные прежние доставки, как `digest::replace_previous` в `digest.rs:807-809`):
- для одиночного напоминания (`src/jobs/delivery.rs`, когда `row.kind ==
  NotificationKind::Reminder` и `row.item_id.is_some()`): найденные `message_id`
  передаются в `replaces` отправляемого `Outgoing::Message`;
- для сводного сообщения после тихих часов (`src/jobs/batch.rs`): для каждого
  кандидата `candidate.entry` вида `Reminder` с `item_id` прежние отдельные
  напоминания собираются в общий `replaces` сводного сообщения с дедупликацией
  `message_id` (например, через общий хелпер наподобие `digest::inherit_replaces`).

Фактическое удаление в Telegram ставит `outbox` только после успешной отправки
нового сообщения: если новое сообщение ушло в `dead`, удаление не ставится и
прежнее сообщение остаётся видимым в чате (отметка `dismissed_at` при этом
остаётся, как и у замены snooze/сводки в `0017`).

### 2. Миграция `0029` и состояние `'unassigned'` в `notice_sync`

**Решение:** миграция `migrations/0029_notice_unassigned.sql` заменяет
именованный `CHECK` без переписывания таблицы (по образцу `0022_admin_telegram.sql`):
```sql
ALTER TABLE notification_deliveries
    DROP CONSTRAINT notification_deliveries_closed_reason,
    ADD CONSTRAINT notification_deliveries_closed_reason CHECK (
        closed_reason IS NULL
        OR closed_reason IN ('completed', 'assigned', 'unassigned')
    );
```
Колонка `closed_reason` имеет тип `text` (не PG enum), а в `v0.3.0` ветка
`match row.closed_reason.as_deref()` в `notice_sync.rs:375` завершается
`_ => return Ok(0)`, поэтому откат образа тегом на `v0.3.0` при наличии строк
`'unassigned'` полностью безопасен.

В `src/jobs/notice_sync.rs`:
1. При `row.closed_at.is_none()` и живой открытой задаче:
   - если `item_assignee_user_id == Some(other)` (`other != notice.user_id`) —
     `close_assigned` (`closed_reason = 'assigned'`);
   - если `notice.kind == NotificationKind::Assignment` и
     `item_assignee_user_id.is_none()` — `close_unassigned`: плашка
     `notify::unassigned_ui(&title)` («👤 Исполнитель снят: <название>» с
     `clip(&title, 100)`, как в `assigned_ui`, и кнопкой «🗑 Убрать»),
     `Outgoing::Delete { cleanup: true }` на `now + 10 мин` и
     `closed_reason = 'unassigned'`.
2. При `row.closed_at.is_some()` — только при живой открытой задаче
   (`notice.item_alive()`) и в пределах 10 минут (`now < closed_at +
   UNDO_WINDOW_MINUTES`):
   - у `Reminder` / `Snooze` при `closed_reason == 'assigned'` и
     `item_assignee_user_id.is_none_or(|a| a == notice.user_id)` — возврат к
     активному напоминанию и отмена удаления;
   - у `Assignment` при `closed_reason IN ('assigned', 'unassigned')`:
     - `item_assignee_user_id == Some(notice.user_id)` → возврат к активному
       уведомлению о назначении и отмена запланированного удаления;
     - `closed_reason == 'assigned'` и `item_assignee_user_id.is_none()` →
       перерисовка в «👤 Исполнитель снят: <название>» и смена
       `closed_reason = 'unassigned'` **без изменения `closed_at`** и
       существующего таймера удаления;
     - `closed_reason == 'unassigned'` и `item_assignee_user_id == Some(other)` →
       перерисовка в «👤 Назначено: <название> · <имя>» и смена
       `closed_reason = 'assigned'` **без изменения `closed_at`**.

### 3. Прямая выборка `list_open_mine_tasks` с теми же фильтрами, что у счётчика

**Решение:** в репозитории `items` добавляется `list_open_mine_tasks(conn,
household_id, user_id)` с точно теми же предикатами, что в `items::open_mine_tasks`
(`src/storage/repositories/items/stats.rs:236-246`):
- `i.household_id = $1` и `mine_predicate("$2")`;
- `i.status = 'open' AND i.deleted_at IS NULL`;
- `l.kind = 'tasks' AND l.deleted_at IS NULL AND NOT l.is_archived`.

В `screens::mine` (`src/telegram/bot/screens.rs`) убирается вызов `items::search`
с `MAX_LIMIT = 50`, результат сортируется `sort_tasks(&mut tasks, ctx.tz,
ctx.now)`, `total = tasks.len()` строго совпадает со счётчиком кнопки меню, а
`page_bounds` и `pager` листают все страницы.

### 4. Цель «Показать ещё» в `notify::digest_ui`

**Решение:** в `src/telegram/bot/notify/mod.rs` при `visible.len() > MAX_LINES`:
- если `hidden_event` → `Screen::Agenda { list: None, page: 0 }`;
- иначе если `view.scope == DigestScope::Mine` → `Screen::Mine { page: 0 }`
  (не зависит от `view.tasks_list`);
- иначе если `let Some(list_id) = view.tasks_list` → `Screen::List { list_id,
  page: 0, edit: false, from_lists: false }`;
- иначе → `Screen::Agenda { list: None, page: 0 }`.

### 5. Автовыдача первичного носителя клавиатуры в `Ctx::present`

**Решение:** в `Ctx::present` (`src/telegram/bot/mod.rs`) сначала строится экран
`screens::build`, и только перед `self.show` (когда `self.user.is_some()`)
решается выдача носителя — это гарантирует, что в `Bot::present_to` (вызывается
из `CaptureWorker` без savepoint) ошибка `Fail::User` при построении экрана не
оставит осиротевший носитель в `outbox`:
- если `self.carrier_pending` установлен явно (`/start`, `/menu`, завершение
  онбординга) и экран — `Menu`/`Welcome` — принудительная отправка и замена
  носителя со сбросом `self.carrier_pending = false`;
- иначе если `views::keyboard_message_id(&mut *self.conn, self.chat_id).await?`
  равен `None` — берётся транзакционная advisory-блокировка чата
  `pg_advisory_xact_lock(KEYBOARD_LOCK_CLASS, (chat_id ^ (chat_id >> 32)) as i32)`
  (`KEYBOARD_LOCK_CLASS = 0x4B45_5942`, `"KEYB"`, не пересекается с
  `DRAFT_LOCK_CLASS` `"DRAF"` и `INSTALLATION_LOCK_CLASS` `"TLRQ"`), под ней
  повторно проверяются `keyboard_message_id.is_none()` и
  `!outbox::has_pending_keyboard(&mut *self.conn, self.chat_id).await?`, после
  чего ставятся `Outgoing::Keyboard`, `self.placement = Placement::Fresh` и
  сбрасывается `self.carrier_pending = false` (чтобы последующий `Menu` в том же
  контексте не ставил второй носитель).

Advisory-блокировка срабатывает только в редком случае `keyboard_message_id IS
NULL` (один раз за жизнь старого чата) и исключает параллельную гонку между
кликами и `CaptureWorker::present_to`. Это касается в том числе `open_menu(ctx,
false)` при тексте «🏠 Меню» в чате без записанного носителя; когда носитель уже
записан, нажатие кнопки новый носитель не шлёт.

## Risks / Trade-offs

- **[Порядок с `0020-backend-debt`]** → Номер миграции `0029` следует за `0028`
  из `0020`, и оба change правят `src/jobs/notice_sync.rs`: `0022` применяется
  после `0020`.
- **[Разовая выдача носителя старому чату при клике по inline-кнопке]** → Экран
  переезжает вниз чата под носитель (`Placement::Fresh`) один раз на чат.

## Migration Plan

1. Применить аддитивную миграцию `0029_notice_unassigned.sql` через `tasklerq
   migrate`.
2. Откат: возврат тега образа на `v0.3.0` без отката БД (`closed_reason` —
   `text`, неизвестное старому образу значение `'unassigned'` безопасно
   игнорируется веткой `_ => return Ok(0)`).
