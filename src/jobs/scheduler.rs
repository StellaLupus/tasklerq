//! Планировщик напоминаний: тик и планирование.
//!
//! Общий каркас доставки живёт в [`crate::jobs::delivery`], правило
//! актуальности — в [`crate::jobs::notice`], тихие часы и пояс получателя — в
//! [`crate::jobs::quiet`]. Сводка живёт в [`crate::jobs::digest`], сводное
//! сообщение — в [`crate::jobs::batch`], уведомление о назначении — в
//! [`crate::jobs::assignment`], синхронизация отправленных уведомлений — в
//! [`crate::jobs::notice_sync`], синхронизация отправленных сводок — в
//! [`crate::jobs::digest_sync`]. Здесь остаются цикл, тик и планирование
//! напоминаний.
//!
//! Один тик выполняет шаги в таком порядке:
//!
//! 1. синхронизирует отправленные уведомления (`sync_completed_notices`,
//!    [`crate::jobs::notice_sync`]): перерисовывает копии напоминаний, чью
//!    задачу выполнили не из них или назначили другому, и возвращает копию,
//!    если причина закрытия исчезла. Шаг стоит первым, до отмены устаревших
//!    доставок, чтобы успеть перерисовать «😴 Напомню …» раньше, чем отмена
//!    уберёт сообщение;
//! 2. обновляет отправленные сводки без касания (`sync_digests`,
//!    [`crate::jobs::digest_sync`]): перерисовывает последнюю сводку
//!    получателя, когда состояние задач из её снимка изменилось любым путём;
//!    трогает только `sent`-сводки, поэтому не зависит от остальных шагов;
//! 3. отменяет `pending`-доставки, вхождение которых больше не актуально
//!    (задача завершена, удалена, срок сдвинулся, получатель сменился,
//!    напоминания или сводка выключены, элемент назначен другому);
//! 4. планирует напоминания для открытых задач и событий со временем, у
//!    которых наступил момент `due_at - lead_minutes` получателя, для
//!    вседневных — у которых наступило локальное `all_day_time` в день
//!    начала; сводки и уведомления о назначении уже стоят в очереди;
//! 5. пересчитывает время отложенных `pending`-доставок по текущим настройкам
//!    получателей: новое время сводки, lead time, пояс и границы тихих часов
//!    применяются без перезапуска;
//! 6. ставит готовые `pending`-доставки в `outbox` одной транзакцией со сменой
//!    статуса и будит outbox-воркер.
//!
//! Переход повторяющихся событий сюда не входит: он живёт в
//! [`crate::jobs::domain::DomainTicker`] и работает всегда, в том числе без
//! Telegram.
//!
//! Время передаётся в [`Scheduler::tick`] снаружи, поэтому тесты двигают его без
//! ожидания. Ключ доставки включает пользователя, элемент, вхождение и тип:
//! повторный тик и перезапуск сервиса не создают второе сообщение. Следующее
//! вхождение повторяющейся задачи получает новый срок, а значит и новый
//! `occurrence_key`.
//!
//! Напоминание получает исполнитель; у задачи без исполнителя (общей) — каждый
//! активный участник household с включёнными напоминаниями, независимо от
//! автора. Ошибка БД на одной записи логируется и не прерывает обработку
//! остальных.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use sqlx::{FromRow, PgConnection, PgPool};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

use super::delivery::{self, DeliveryScope};
use super::keys::{ReminderKey, parse_reminder_key};
use super::notice::{
    NoticeRow, all_day_eve_enabled, effective_offsets, priority_allows, reminder_mode_from_db,
    reminder_offsets_from_db,
};
use super::quiet::resolved_timezone;
use super::{assignment, batch, digest, digest_sync, notice_sync};
use crate::domain::events::is_past;
use crate::domain::models::{ItemPriority, ItemReminderMode};
use crate::domain::recurrence::resolve_local;
use crate::domain::settings::{
    DEFAULT_ALL_DAY_EVE_TIME, MAX_REMINDER_OFFSET_MINUTES, NotificationSettings, parse_hhmm,
};
use crate::storage::repositories::notifications::{
    self, NewDelivery, NotificationKind, snooze_key_time,
};
use crate::telegram::bot::notify;

pub use super::keys::{
    all_day_eve_occurrence_key, all_day_in_day_occurrence_key, all_day_occurrence_key,
    evening_digest_occurrence_key, occurrence_key, overdue_all_day_occurrence_key,
    overdue_timed_occurrence_key, remind_at_occurrence_key, snooze_origin,
    timed_offset_occurrence_key,
};

/// Интервал планировщика.
pub const TICK_INTERVAL: StdDuration = StdDuration::from_secs(30);

/// Время вседневного напоминания по умолчанию.
const DEFAULT_ALL_DAY_TIME: &str = "09:00";

/// Итог одного тика.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickStats {
    /// Создано новых записей доставки.
    pub planned: u64,
    /// Передано в outbox сообщений.
    pub delivered: u64,
    /// Отменено устаревших записей.
    pub cancelled: u64,
    /// Изменено сообщений синхронизацией отправленных уведомлений и сводок.
    pub synced: u64,
}

/// Планировщик уведомлений.
pub struct Scheduler {
    pool: PgPool,
    wake_outbox: Arc<Notify>,
}

impl Scheduler {
    /// Создать планировщик.
    pub fn new(pool: PgPool, wake_outbox: Arc<Notify>) -> Self {
        Self { pool, wake_outbox }
    }

    /// Один тик на момент `now`.
    ///
    /// Каждый шаг выполняется отдельно: ошибка одного пишется с названием
    /// шага и не отменяет остальные. `Err` возвращается, если упал хотя бы
    /// один шаг, — ошибкой последнего из них.
    pub async fn tick(&self, now: DateTime<Utc>) -> Result<TickStats, sqlx::Error> {
        let mut stats = TickStats::default();
        let mut last_error = None;
        // Пересчёт времени не меняет `TickStats`: раньше его результат тоже
        // не учитывался.
        let mut rescheduled = 0;

        // Синхронизация отправленных уведомлений идёт до отмены устаревших
        // записей: иначе отмена pending-snooze из 0017 успела бы убрать
        // сообщение «😴 Напомню …» раньше, чем шаг перерисует его в
        // «✅ Выполнено» / «👤 Назначено» (0018, решение 4).
        step(
            "sync_completed_notices",
            notice_sync::sync(&self.pool, now),
            &mut stats.synced,
            &mut last_error,
        )
        .await;
        // Обновление отправленных сводок без касания (0019, решение 6):
        // независимый шаг, трогает только `sent`-сводки, поэтому отмена
        // устаревших `pending`-записей ниже ему не мешает.
        step(
            "sync_digests",
            digest_sync::sync(&self.pool, now),
            &mut stats.synced,
            &mut last_error,
        )
        .await;
        step(
            "cancel_stale reminders",
            delivery::cancel_stale(&self.pool, now, DeliveryScope::Reminder),
            &mut stats.cancelled,
            &mut last_error,
        )
        .await;
        step(
            "cancel_stale digests",
            delivery::cancel_stale(&self.pool, now, DeliveryScope::Digest),
            &mut stats.cancelled,
            &mut last_error,
        )
        .await;
        step(
            "cancel_stale assignments",
            delivery::cancel_stale(&self.pool, now, DeliveryScope::Assignment),
            &mut stats.cancelled,
            &mut last_error,
        )
        .await;
        step(
            "plan reminders",
            plan_reminders(&self.pool, now),
            &mut stats.planned,
            &mut last_error,
        )
        .await;
        step(
            "plan digest",
            digest::plan(&self.pool, now),
            &mut stats.planned,
            &mut last_error,
        )
        .await;

        // Настройки читаются на каждом тике: новое время сводки, lead time,
        // пояс или границы тихих часов применяются без перезапуска. Время
        // считается идемпотентно, поэтому повторный тик не сбрасывает уже
        // отложенную запись обратно в прошлое.
        step(
            "reschedule reminders",
            delivery::reschedule_pending(
                &self.pool,
                now,
                DeliveryScope::Reminder,
                reminder_intended,
            ),
            &mut rescheduled,
            &mut last_error,
        )
        .await;
        step(
            "reschedule digest",
            digest::reschedule(&self.pool, now),
            &mut rescheduled,
            &mut last_error,
        )
        .await;
        step(
            "reschedule assignments",
            assignment::reschedule(&self.pool, now),
            &mut rescheduled,
            &mut last_error,
        )
        .await;

        // Сначала собираем отложенные тихими часами уведомления в одно
        // сообщение; одиночные и неотложенные записи затем уходят обычным
        // путём. Сводка в батч не входит и доставляется отдельно.
        step(
            "deliver batches",
            batch::deliver_batches(&self.pool, now),
            &mut stats.delivered,
            &mut last_error,
        )
        .await;
        step(
            "deliver reminders",
            delivery::deliver_due(&self.pool, now, DeliveryScope::Reminder),
            &mut stats.delivered,
            &mut last_error,
        )
        .await;
        step(
            "deliver digests",
            delivery::deliver_due(&self.pool, now, DeliveryScope::Digest),
            &mut stats.delivered,
            &mut last_error,
        )
        .await;
        step(
            "deliver assignments",
            delivery::deliver_due(&self.pool, now, DeliveryScope::Assignment),
            &mut stats.delivered,
            &mut last_error,
        )
        .await;

        if stats.delivered > 0 || stats.synced > 0 {
            self.wake_outbox.notify_one();
        }

        match last_error {
            Some(error) => Err(error),
            None => Ok(stats),
        }
    }

    /// Цикл до сигнала остановки.
    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let mut interval = tokio::time::interval(TICK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            if *shutdown.borrow() {
                return;
            }
            tokio::select! {
                _ = shutdown.changed() => return,
                _ = interval.tick() => {
                    if let Err(error) = self.tick(Utc::now()).await {
                        tracing::error!(%error, "notification scheduler tick failed");
                    }
                }
            }
        }
    }
}

/// Выполнить один шаг тика.
///
/// Ошибка пишется в лог с названием шага и запоминается как последняя, но не
/// прерывает остальные шаги.
async fn step(
    name: &'static str,
    future: impl Future<Output = Result<u64, sqlx::Error>>,
    total: &mut u64,
    last_error: &mut Option<sqlx::Error>,
) {
    match future.await {
        Ok(rows) => *total += rows,
        Err(error) => {
            tracing::error!(step = name, %error, "notification scheduler step failed");
            *last_error = Some(error);
        }
    }
}

/// Момент, в который напоминание должно уйти по текущим настройкам.
///
/// `None` — вхождение больше не планируется: устарело или ключ повреждён.
fn reminder_intended(row: &NoticeRow) -> Option<DateTime<Utc>> {
    if row.is_snooze() {
        // Время snooze зафиксировано в ключе: повторный расчёт не должен
        // сдвигать его из-за позднего тика.
        return snooze_key_time(&row.occurrence_key);
    }
    if !row.item_valid() {
        return None;
    }
    let settings = row.settings();
    match parse_reminder_key(&row.occurrence_key)? {
        ReminderKey::TimedOffset { due_at, offset } => {
            if row.item_due_at != Some(due_at) || row.item_due_date.is_some() {
                return None;
            }
            Some(due_at - Duration::minutes(i64::from(offset)))
        }
        ReminderKey::LegacyTimed { due_at } => {
            if row.item_due_at != Some(due_at) || row.item_due_date.is_some() {
                return None;
            }
            let lead = row
                .effective_offsets(&settings)
                .into_iter()
                .min()
                .unwrap_or(settings.lead_minutes);
            Some(due_at - Duration::minutes(i64::from(lead)))
        }
        ReminderKey::AllDayInDay { due_date, .. } => {
            if row.item_due_date != Some(due_date) || row.item_due_at.is_some() {
                return None;
            }
            let time = parse_hhmm(&settings.all_day_time, "all-day reminder time")
                .unwrap_or_else(|_| default_all_day_time());
            resolve_local(row.timezone(), due_date, time).ok()
        }
        ReminderKey::AllDayEve { due_date } => {
            if row.item_due_date != Some(due_date) || row.item_due_at.is_some() {
                return None;
            }
            let time = parse_hhmm(&settings.all_day_eve_time, "all-day eve reminder time")
                .unwrap_or_else(|_| default_all_day_eve_time());
            resolve_local(row.timezone(), due_date - Duration::days(1), time).ok()
        }
        ReminderKey::RemindAt { at } => {
            if row.item_remind_at != Some(at) {
                return None;
            }
            Some(at)
        }
        ReminderKey::OverdueTimed { due_at, attempt } => {
            if row.item_due_at != Some(due_at) || row.item_due_date.is_some() {
                return None;
            }
            let repeat = Duration::hours(i64::from(settings.overdue_repeat_hours));
            let base = due_at + repeat * i32::from(attempt);
            Some(overdue_intended(
                base,
                repeat,
                row.last_snooze_sent_at,
                row.last_overdue_sent_at,
            ))
        }
        ReminderKey::OverdueAllDay { due_date, attempt } => {
            if row.item_due_date != Some(due_date) || row.item_due_at.is_some() {
                return None;
            }
            let time = parse_hhmm(&settings.all_day_time, "all-day reminder time")
                .unwrap_or_else(|_| default_all_day_time());
            let first = resolve_local(row.timezone(), due_date + Duration::days(1), time).ok()?;
            let repeat = Duration::hours(i64::from(settings.overdue_repeat_hours));
            let base = first + repeat * i32::from(attempt.saturating_sub(1));
            Some(overdue_intended(
                base,
                repeat,
                row.last_snooze_sent_at,
                row.last_overdue_sent_at,
            ))
        }
    }
}

fn overdue_intended(
    base: DateTime<Utc>,
    repeat: Duration,
    last_snooze_sent_at: Option<DateTime<Utc>>,
    last_overdue_sent_at: Option<DateTime<Utc>>,
) -> DateTime<Utc> {
    let mut target = base;
    if let Some(snooze_sent) = last_snooze_sent_at {
        target = target.max(snooze_sent + repeat);
    }
    if let Some(overdue_sent) = last_overdue_sent_at {
        target = target.max(overdue_sent + repeat);
    }
    target
}

#[derive(FromRow)]
struct ReminderCandidate {
    item_id: Uuid,
    household_id: Uuid,
    user_id: Uuid,
    list_kind: String,
    priority: ItemPriority,
    due_at: Option<DateTime<Utc>>,
    due_date: Option<NaiveDate>,
    end_at: Option<DateTime<Utc>>,
    end_date: Option<NaiveDate>,
    reminder_mode: Option<String>,
    reminder_offsets: Option<Vec<i32>>,
    remind_at: Option<DateTime<Utc>>,
    settings: serde_json::Value,
    user_timezone: Option<String>,
    household_timezone: String,
}

impl ReminderCandidate {
    fn reminder_mode(&self) -> ItemReminderMode {
        reminder_mode_from_db(self.reminder_mode.as_deref())
    }

    fn reminder_offsets_u16(&self) -> Option<Vec<u16>> {
        reminder_offsets_from_db(self.reminder_offsets.as_deref())
    }
}

#[derive(FromRow)]
struct ExistingReminderRow {
    user_id: Uuid,
    item_id: Uuid,
    occurrence_key: String,
    status: String,
    effective_sent_at: DateTime<Utc>,
}

#[derive(FromRow)]
struct OverdueSnoozeRow {
    user_id: Uuid,
    item_id: Uuid,
    origin_key: String,
    has_active_snooze: bool,
    last_snooze_sent_at: Option<DateTime<Utc>>,
}

/// Запланировать напоминания, момент которых уже наступил:
/// - timed-смещения (`#m<offset>`), выбирая только одно ближайшее наступившее;
/// - вседневные в день срока (`#d0`) и накануне (`#d1`);
/// - разовые `remind_at` (`at:<ts>`);
/// - повторы по просроченным задачам (`#overdue:<1..=3>`) с защитой от шторма.
async fn plan_reminders(pool: &PgPool, now: DateTime<Utc>) -> Result<u64, sqlx::Error> {
    let horizon = now + Duration::minutes(i64::from(MAX_REMINDER_OFFSET_MINUTES));
    let utc_today = now.date_naive();
    let date_from = utc_today - Duration::days(1);
    let date_to = utc_today + Duration::days(2);

    let candidates: Vec<ReminderCandidate> = sqlx::query_as(
        "SELECT i.id AS item_id, i.household_id, u.id AS user_id,
                l.kind::text AS list_kind,
                i.priority,
                i.due_at, i.due_date, i.end_at, i.end_date,
                i.reminder_mode, i.reminder_offsets, i.remind_at,
                u.settings, u.timezone AS user_timezone,
                h.timezone AS household_timezone
         FROM items i
         JOIN lists l
           ON l.id = i.list_id AND l.deleted_at IS NULL
          AND NOT l.is_archived AND l.kind IN ('tasks', 'events')
         JOIN households h ON h.id = i.household_id AND h.deleted_at IS NULL
         JOIN users u
           ON u.household_id = i.household_id
          AND u.deleted_at IS NULL
          AND (i.assignee_user_id IS NULL OR u.id = i.assignee_user_id)
          AND u.settings->'notifications'->'reminders_enabled' IS DISTINCT FROM 'false'::jsonb
         WHERE i.status = 'open' AND i.deleted_at IS NULL
           AND COALESCE(i.reminder_mode, 'default') <> 'mute'
           AND (
               (i.due_at IS NOT NULL AND i.due_at > $1 AND i.due_at <= $2)
               OR (i.due_date IS NOT NULL AND i.due_date BETWEEN $3 AND $4)
               OR (
                   i.remind_at IS NOT NULL
                   AND i.remind_at <= $1
                   AND NOT EXISTS (
                       SELECT 1 FROM notification_deliveries d
                       WHERE d.user_id = u.id AND d.item_id = i.id
                         AND d.kind = 'reminder'
                         AND d.status IN ('pending', 'sent')
                         AND d.occurrence_key = 'at:' || to_char(
                             i.remind_at AT TIME ZONE 'UTC',
                             'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'
                         )
                   )
               )
               OR (
                   l.kind = 'tasks'
                   AND u.settings->'notifications'->'overdue_repeat_enabled' = 'true'::jsonb
                   AND (
                       (i.due_at IS NOT NULL AND i.due_at < $1)
                       OR (i.due_date IS NOT NULL AND i.due_date <= $5)
                   )
               )
           )
         ORDER BY i.id, u.id",
    )
    .bind(now)
    .bind(horizon)
    .bind(date_from)
    .bind(date_to)
    .bind(utc_today)
    .fetch_all(pool)
    .await?;

    if candidates.is_empty() {
        return Ok(0);
    }

    let mut conn = pool.acquire().await?;
    let existing_by_pair = load_existing_reminders_batch(&mut conn, &candidates).await?;
    let snooze_by_key = load_overdue_snooze_batch(&mut conn, &candidates, now).await?;

    let mut planned = 0;
    for candidate in &candidates {
        let settings = NotificationSettings::from_settings(&candidate.settings);
        let mode = candidate.reminder_mode();
        if !settings.reminders_enabled || mode == ItemReminderMode::Mute {
            continue;
        }
        let custom_offsets = candidate.reminder_offsets_u16();
        let timezone = resolved_timezone(
            candidate.user_timezone.as_deref(),
            Some(&candidate.household_timezone),
        );
        let household_tz = resolved_timezone(None, Some(&candidate.household_timezone));
        let user_local_today = now.with_timezone(&timezone).date_naive();
        let is_event = candidate.list_kind == "events";
        let is_task = candidate.list_kind == "tasks";
        let event_passed = is_event
            && is_past(
                candidate.due_at,
                candidate.due_date,
                candidate.end_at,
                candidate.end_date,
                household_tz,
                now,
            );
        let priority_ok = priority_allows(is_task, mode, candidate.priority, &settings);
        let rows = existing_by_pair
            .get(&(candidate.user_id, candidate.item_id))
            .map_or(&[][..], Vec::as_slice);

        // 1. Разовое напоминание `at:<ts>` (перекрывает `reminder_min_priority`).
        if let Some(remind_at) = candidate.remind_at
            && remind_at <= now
            && !event_passed
        {
            let key = remind_at_occurrence_key(remind_at);
            if !rows.iter().any(|r| r.occurrence_key == key) {
                planned += try_insert(&mut conn, candidate, &key, remind_at, now).await;
            }
        }

        // 2. Timed offsets (`due_at > now`).
        if let (Some(due_at), None) = (candidate.due_at, candidate.due_date)
            && due_at > now
            && priority_ok
        {
            let offsets = effective_offsets(mode, custom_offsets.as_deref(), &settings, is_event);
            let nearest_triggered = offsets
                .into_iter()
                .filter(|&offset| due_at - Duration::minutes(i64::from(offset)) <= now)
                .min();
            if let Some(offset) = nearest_triggered {
                let legacy_key = occurrence_key(due_at);
                let legacy_pending = rows
                    .iter()
                    .any(|r| r.occurrence_key == legacy_key && r.status == "pending");
                let legacy_sent_at = rows
                    .iter()
                    .filter(|r| r.occurrence_key == legacy_key && r.status == "sent")
                    .map(|r| r.effective_sent_at)
                    .max();
                let scheduled_at = due_at - Duration::minutes(i64::from(offset));
                let suppressed_by_legacy =
                    legacy_sent_at.is_some_and(|sent_at| scheduled_at <= sent_at);
                let key = timed_offset_occurrence_key(due_at, offset);
                if !legacy_pending
                    && !suppressed_by_legacy
                    && !rows.iter().any(|r| r.occurrence_key == key)
                {
                    planned += try_insert(&mut conn, candidate, &key, scheduled_at, now).await;
                }
            }
        }

        // 3. Вседневные `#d1` (накануне) и `#d0` (в день срока).
        if let (None, Some(due_date)) = (candidate.due_at, candidate.due_date)
            && priority_ok
            && !event_passed
        {
            let eve_enabled = all_day_eve_enabled(mode, custom_offsets.as_deref(), &settings);
            let check_eve = eve_enabled && due_date == user_local_today + Duration::days(1);
            let check_in_day = due_date == user_local_today;

            if check_eve || check_in_day {
                let legacy_key = all_day_occurrence_key(due_date);
                let legacy_pending = rows
                    .iter()
                    .any(|r| r.occurrence_key == legacy_key && r.status == "pending");
                let legacy_sent = rows
                    .iter()
                    .any(|r| r.occurrence_key == legacy_key && r.status == "sent");

                if !legacy_pending {
                    if check_eve {
                        let eve_time =
                            parse_hhmm(&settings.all_day_eve_time, "all-day eve reminder time")
                                .unwrap_or_else(|_| default_all_day_eve_time());
                        match resolve_local(timezone, due_date - Duration::days(1), eve_time) {
                            Ok(scheduled_at) if scheduled_at <= now => {
                                let key = all_day_eve_occurrence_key(due_date);
                                if !rows.iter().any(|r| r.occurrence_key == key) {
                                    planned +=
                                        try_insert(&mut conn, candidate, &key, scheduled_at, now)
                                            .await;
                                }
                            }
                            Ok(_) => {}
                            Err(error) => tracing::error!(
                                item_id = %candidate.item_id,
                                user_id = %candidate.user_id,
                                %error,
                                "failed to resolve all-day eve reminder time"
                            ),
                        }
                    }

                    if check_in_day && !legacy_sent {
                        let day_time = parse_hhmm(&settings.all_day_time, "all-day reminder time")
                            .unwrap_or_else(|_| default_all_day_time());
                        match resolve_local(timezone, due_date, day_time) {
                            Ok(scheduled_at) if scheduled_at <= now => {
                                let key = all_day_in_day_occurrence_key(due_date);
                                if !rows.iter().any(|r| r.occurrence_key == key) {
                                    planned +=
                                        try_insert(&mut conn, candidate, &key, scheduled_at, now)
                                            .await;
                                }
                            }
                            Ok(_) => {}
                            Err(error) => tracing::error!(
                                item_id = %candidate.item_id,
                                user_id = %candidate.user_id,
                                %error,
                                "failed to resolve all-day reminder time"
                            ),
                        }
                    }
                }
            }
        }

        // 4. Повторы по просроченным задачам `#overdue:<1..=3>`.
        if is_task
            && settings.overdue_repeat_enabled
            && settings.overdue_min_priority.matches(candidate.priority)
        {
            let overdue_base = match (candidate.due_at, candidate.due_date) {
                (Some(due_at), None) if due_at < now => Some((Some(due_at), None)),
                (None, Some(due_date)) if due_date < user_local_today => {
                    Some((None, Some(due_date)))
                }
                _ => None,
            };
            if let Some((due_at, due_date)) = overdue_base {
                let origin = snooze_origin(due_at, due_date);
                let (has_active_snooze, last_snooze_sent_at) = snooze_by_key
                    .get(&(candidate.user_id, candidate.item_id, origin))
                    .copied()
                    .unwrap_or((false, None));
                if !has_active_snooze {
                    let mut has_pending_overdue = false;
                    let mut last_overdue_sent_at: Option<DateTime<Utc>> = None;
                    let mut max_sent_attempt: u8 = 0;

                    for row in rows {
                        let attempt =
                            match (parse_reminder_key(&row.occurrence_key), due_at, due_date) {
                                (
                                    Some(ReminderKey::OverdueTimed {
                                        due_at: key_due,
                                        attempt,
                                    }),
                                    Some(item_due),
                                    None,
                                ) if key_due == item_due => Some(attempt),
                                (
                                    Some(ReminderKey::OverdueAllDay {
                                        due_date: key_date,
                                        attempt,
                                    }),
                                    None,
                                    Some(item_date),
                                ) if key_date == item_date => Some(attempt),
                                _ => None,
                            };
                        let Some(attempt) = attempt else {
                            continue;
                        };
                        if row.status == "pending" {
                            has_pending_overdue = true;
                            break;
                        }
                        if row.status == "sent" {
                            max_sent_attempt = max_sent_attempt.max(attempt);
                            last_overdue_sent_at =
                                Some(last_overdue_sent_at.map_or(row.effective_sent_at, |prev| {
                                    prev.max(row.effective_sent_at)
                                }));
                        }
                    }

                    let repeat = Duration::hours(i64::from(settings.overdue_repeat_hours));
                    let next_attempt = max_sent_attempt.saturating_add(1);
                    let cooled_down = !last_overdue_sent_at.is_some_and(|sent| now < sent + repeat)
                        && !last_snooze_sent_at.is_some_and(|sent| now < sent + repeat);

                    if !has_pending_overdue
                        && cooled_down
                        && next_attempt <= settings.overdue_repeat_max
                    {
                        let base_slot = match (due_at, due_date) {
                            (Some(due_at), None) => Some(due_at + repeat * i32::from(next_attempt)),
                            (None, Some(due_date)) => {
                                let day_time =
                                    parse_hhmm(&settings.all_day_time, "all-day reminder time")
                                        .unwrap_or_else(|_| default_all_day_time());
                                match resolve_local(
                                    timezone,
                                    due_date + Duration::days(1),
                                    day_time,
                                ) {
                                    Ok(first) => Some(first + repeat * i32::from(next_attempt - 1)),
                                    Err(error) => {
                                        tracing::error!(
                                            item_id = %candidate.item_id,
                                            user_id = %candidate.user_id,
                                            %error,
                                            "failed to resolve overdue all-day reminder time"
                                        );
                                        None
                                    }
                                }
                            }
                            _ => None,
                        };

                        if let Some(base_slot) = base_slot {
                            let target_at = overdue_intended(
                                base_slot,
                                repeat,
                                last_snooze_sent_at,
                                last_overdue_sent_at,
                            );
                            if target_at <= now {
                                let key = match (due_at, due_date) {
                                    (Some(due_at), None) => {
                                        overdue_timed_occurrence_key(due_at, next_attempt)
                                    }
                                    (None, Some(due_date)) => {
                                        overdue_all_day_occurrence_key(due_date, next_attempt)
                                    }
                                    _ => continue,
                                };
                                planned += try_insert(&mut conn, candidate, &key, now, now).await;
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(planned)
}

/// Пакетно загрузить существующие `pending`/`sent`-напоминания для всех пар
/// `(user_id, item_id)` из списка кандидатов.
async fn load_existing_reminders_batch(
    conn: &mut PgConnection,
    candidates: &[ReminderCandidate],
) -> Result<HashMap<(Uuid, Uuid), Vec<ExistingReminderRow>>, sqlx::Error> {
    let mut user_ids = Vec::with_capacity(candidates.len());
    let mut item_ids = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        user_ids.push(candidate.user_id);
        item_ids.push(candidate.item_id);
    }
    let rows: Vec<ExistingReminderRow> = sqlx::query_as(
        "SELECT d.user_id, d.item_id, d.occurrence_key, d.status::text AS status,
                COALESCE(o.sent_at, o.created_at, GREATEST(d.created_at, d.scheduled_at))
                    AS effective_sent_at
         FROM unnest($1::uuid[], $2::uuid[]) AS p(user_id, item_id)
         JOIN notification_deliveries d
           ON d.user_id = p.user_id AND d.item_id = p.item_id
          AND d.kind = 'reminder'
          AND d.status IN ('pending', 'sent')
         LEFT JOIN outbox o ON o.seq = d.outbox_seq",
    )
    .bind(&user_ids)
    .bind(&item_ids)
    .fetch_all(&mut *conn)
    .await?;

    let mut map: HashMap<(Uuid, Uuid), Vec<ExistingReminderRow>> = HashMap::new();
    for row in rows {
        map.entry((row.user_id, row.item_id)).or_default().push(row);
    }
    Ok(map)
}

/// Пакетно загрузить состояние `snooze` для всех просроченных кандидатов-задач.
async fn load_overdue_snooze_batch(
    conn: &mut PgConnection,
    candidates: &[ReminderCandidate],
    now: DateTime<Utc>,
) -> Result<HashMap<(Uuid, Uuid, String), (bool, Option<DateTime<Utc>>)>, sqlx::Error> {
    let mut user_ids = Vec::new();
    let mut item_ids = Vec::new();
    let mut origins = Vec::new();

    for candidate in candidates {
        if candidate.list_kind != "tasks" {
            continue;
        }
        let settings = NotificationSettings::from_settings(&candidate.settings);
        if !settings.reminders_enabled
            || !settings.overdue_repeat_enabled
            || candidate.reminder_mode() == ItemReminderMode::Mute
            || !settings.overdue_min_priority.matches(candidate.priority)
        {
            continue;
        }
        let timezone = resolved_timezone(
            candidate.user_timezone.as_deref(),
            Some(&candidate.household_timezone),
        );
        let user_local_today = now.with_timezone(&timezone).date_naive();
        let is_overdue = match (candidate.due_at, candidate.due_date) {
            (Some(due_at), None) => due_at < now,
            (None, Some(due_date)) => due_date < user_local_today,
            _ => false,
        };
        if !is_overdue {
            continue;
        }
        user_ids.push(candidate.user_id);
        item_ids.push(candidate.item_id);
        origins.push(snooze_origin(candidate.due_at, candidate.due_date));
    }

    if user_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let rows: Vec<OverdueSnoozeRow> = sqlx::query_as(
        "SELECT p.user_id, p.item_id, p.origin_key,
                EXISTS (
                    SELECT 1 FROM notification_deliveries s
                    WHERE s.user_id = p.user_id AND s.item_id = p.item_id
                      AND s.kind = 'snooze' AND s.status = 'pending'
                      AND s.origin_key = p.origin_key
                ) AS has_active_snooze,
                (
                    SELECT MAX(COALESCE(o.sent_at, o.created_at, GREATEST(s.created_at, s.scheduled_at)))
                    FROM notification_deliveries s
                    LEFT JOIN outbox o ON o.seq = s.outbox_seq
                    WHERE s.user_id = p.user_id AND s.item_id = p.item_id
                      AND s.kind = 'snooze' AND s.status = 'sent'
                      AND s.origin_key = p.origin_key
                ) AS last_snooze_sent_at
         FROM unnest($1::uuid[], $2::uuid[], $3::text[]) AS p(user_id, item_id, origin_key)",
    )
    .bind(&user_ids)
    .bind(&item_ids)
    .bind(&origins)
    .fetch_all(&mut *conn)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| {
            (
                (row.user_id, row.item_id, row.origin_key),
                (row.has_active_snooze, row.last_snooze_sent_at),
            )
        })
        .collect())
}

async fn try_insert(
    conn: &mut PgConnection,
    candidate: &ReminderCandidate,
    key: &str,
    scheduled_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> u64 {
    match insert_reminder(conn, candidate, key, scheduled_at, now).await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::error!(
                item_id = %candidate.item_id,
                user_id = %candidate.user_id,
                occurrence_key = key,
                %error,
                "failed to plan notification delivery"
            );
            0
        }
    }
}

fn default_all_day_time() -> NaiveTime {
    parse_hhmm(DEFAULT_ALL_DAY_TIME, "all-day reminder time").expect("valid default time")
}

fn default_all_day_eve_time() -> NaiveTime {
    parse_hhmm(DEFAULT_ALL_DAY_EVE_TIME, "all-day eve reminder time").expect("valid default time")
}

/// Вставить напоминание, если такого актуального вхождения ещё нет.
async fn insert_reminder(
    conn: &mut PgConnection,
    candidate: &ReminderCandidate,
    key: &str,
    scheduled_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    let delivery = NewDelivery {
        household_id: candidate.household_id,
        user_id: candidate.user_id,
        item_id: Some(candidate.item_id),
        kind: NotificationKind::Reminder,
        occurrence_key: key,
        origin_key: None,
        replaces_message_id: None,
        scheduled_at,
    };
    notifications::insert(conn, &delivery, now).await
}

/// Определить заголовок напоминания по виду доставки и ключу вхождения.
///
/// Если срок элемента уже изменился относительно ключа (например, при возврате
/// копии в `notice_sync::maybe_return` после переноса срока), возвращается
/// нейтральный «⏰ Пора», чтобы заголовок не противоречил телу сообщения.
pub(crate) fn reminder_heading(row: &NoticeRow, now: DateTime<Utc>) -> notify::ReminderHeading {
    if row.is_snooze() {
        return notify::ReminderHeading::Now;
    }
    let today = now.with_timezone(&row.timezone()).date_naive();
    match parse_reminder_key(&row.occurrence_key) {
        Some(ReminderKey::TimedOffset { due_at, .. } | ReminderKey::LegacyTimed { due_at }) => {
            if row.item_due_at != Some(due_at) || row.item_due_date.is_some() {
                return notify::ReminderHeading::Now;
            }
            let seconds = (due_at - now).num_seconds();
            if seconds > 0 {
                let mins = (seconds + 59) / 60;
                let mins = u16::try_from(mins).unwrap_or(u16::MAX);
                notify::ReminderHeading::InMinutes(mins)
            } else {
                notify::ReminderHeading::Now
            }
        }
        Some(ReminderKey::AllDayInDay { due_date, .. }) => {
            if row.item_due_date == Some(due_date) && row.item_due_at.is_none() && due_date == today
            {
                notify::ReminderHeading::Today
            } else {
                notify::ReminderHeading::Now
            }
        }
        Some(ReminderKey::AllDayEve { due_date }) => {
            if row.item_due_date == Some(due_date) && row.item_due_at.is_none() {
                if due_date == today + Duration::days(1) {
                    notify::ReminderHeading::Tomorrow
                } else if due_date == today {
                    notify::ReminderHeading::Today
                } else {
                    notify::ReminderHeading::Now
                }
            } else {
                notify::ReminderHeading::Now
            }
        }
        Some(ReminderKey::RemindAt { at }) => {
            if row.item_remind_at == Some(at) {
                notify::ReminderHeading::RemindAt
            } else {
                notify::ReminderHeading::Now
            }
        }
        Some(ReminderKey::OverdueTimed { due_at, .. }) => {
            if row.item_due_at == Some(due_at) && row.item_due_date.is_none() {
                notify::ReminderHeading::Overdue
            } else {
                notify::ReminderHeading::Now
            }
        }
        Some(ReminderKey::OverdueAllDay { due_date, .. }) => {
            if row.item_due_date == Some(due_date) && row.item_due_at.is_none() {
                notify::ReminderHeading::Overdue
            } else {
                notify::ReminderHeading::Now
            }
        }
        None => notify::ReminderHeading::Now,
    }
}

/// Собрать сообщение напоминания; `None` — запись отменена.
pub(crate) async fn reminder_message(
    conn: &mut PgConnection,
    row: &NoticeRow,
    telegram_user_id: i64,
    now: DateTime<Utc>,
) -> Result<Option<String>, sqlx::Error> {
    let Some((item, list)) = delivery::load_item_and_list(conn, row, now).await? else {
        return Ok(None);
    };
    let heading = reminder_heading(row, now);
    let settings = row.settings();
    let ui = notify::reminder_ui(
        &item,
        &list,
        row.timezone(),
        now,
        heading,
        &settings.all_day_time,
    );
    notify::render_notice(conn, telegram_user_id, row.household_id, &ui, now)
        .await
        .map(Some)
}
