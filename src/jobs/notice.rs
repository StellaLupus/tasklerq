//! Общая актуальность записи доставки.
//!
//! Одиночная доставка, отмена устаревших записей и сборка сводного сообщения
//! используют один снимок `notification_deliveries` с текущим состоянием
//! получателя, задачи и списка. Здесь же живёт правило актуальности для всех
//! видов уведомлений: у каждого вида свой [`is_stale`](NoticeRow::is_stale).

use chrono::{DateTime, Duration, NaiveDate, Utc};
use chrono_tz::Tz;
use sqlx::FromRow;
use uuid::Uuid;

use super::keys::{
    DigestKind, ReminderKey, digest_key_date, digest_kind, parse_reminder_key, snooze_origin,
};
use super::quiet::{in_overnight_quiet_ending_on, resolved_timezone};
use crate::domain::events::is_past;
use crate::domain::models::{ItemPriority, ItemReminderMode, ItemStatus};
use crate::domain::settings::NotificationSettings;
use crate::storage::repositories::notifications::NotificationKind;

/// Колонки записи доставки и связанных строк для [`NoticeRow`].
pub(crate) const NOTICE_ROW_COLUMNS: &str = "d.id, d.household_id, d.user_id, d.kind,
        d.occurrence_key, d.origin_key, d.replaces_message_id,
        d.scheduled_at, d.deferred, d.batched, d.created_at,
        i.id AS item_id, i.title AS item_title, i.status AS item_status,
        i.priority AS item_priority,
        i.deleted_at AS item_deleted_at, i.due_at AS item_due_at,
        i.due_date AS item_due_date, i.end_at AS item_end_at,
        i.end_date AS item_end_date,
        i.assignee_user_id AS item_assignee_user_id,
        i.reminder_mode AS item_reminder_mode,
        i.reminder_offsets AS item_reminder_offsets,
        i.remind_at AS item_remind_at,
        l.id AS list_id, l.kind::text AS list_kind,
        l.deleted_at AS list_deleted_at, l.is_archived AS list_archived,
        u.id AS recipient_id, u.deleted_at AS recipient_deleted_at,
        u.household_id AS recipient_household_id, u.timezone AS recipient_timezone,
        u.settings AS recipient_settings, u.telegram_user_id, u.telegram_chat_id,
        h.id AS household_found, h.deleted_at AS household_deleted_at,
        h.timezone AS household_timezone,
        CASE
            WHEN d.kind = 'reminder' AND d.occurrence_key LIKE '%#overdue:%' THEN
                EXISTS (
                    SELECT 1 FROM notification_deliveries s
                    WHERE s.user_id = d.user_id
                      AND s.item_id = d.item_id
                      AND s.kind = 'snooze'
                      AND s.status = 'pending'
                      AND s.origin_key = CASE
                          WHEN i.due_at IS NOT NULL AND i.due_date IS NULL
                          THEN to_char(i.due_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')
                          WHEN i.due_at IS NULL AND i.due_date IS NOT NULL
                          THEN 'date:' || i.due_date::text
                          ELSE 'no-due'
                      END
                )
            ELSE FALSE
        END AS has_active_snooze,
        CASE
            WHEN d.kind = 'reminder' AND d.occurrence_key LIKE '%#overdue:%' THEN
                (
                    SELECT MAX(COALESCE(so.sent_at, so.created_at, GREATEST(s.created_at, s.scheduled_at)))
                    FROM notification_deliveries s
                    LEFT JOIN outbox so ON so.seq = s.outbox_seq
                    WHERE s.user_id = d.user_id
                      AND s.item_id = d.item_id
                      AND s.kind = 'snooze'
                      AND s.status = 'sent'
                      AND s.origin_key = CASE
                          WHEN i.due_at IS NOT NULL AND i.due_date IS NULL
                          THEN to_char(i.due_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')
                          WHEN i.due_at IS NULL AND i.due_date IS NOT NULL
                          THEN 'date:' || i.due_date::text
                          ELSE 'no-due'
                      END
                )
            ELSE NULL
        END AS last_snooze_sent_at,
        CASE
            WHEN d.kind = 'reminder' AND d.occurrence_key LIKE '%#overdue:%' THEN
                (
                    SELECT MAX(COALESCE(oo.sent_at, oo.created_at, GREATEST(s.created_at, s.scheduled_at)))
                    FROM notification_deliveries s
                    LEFT JOIN outbox oo ON oo.seq = s.outbox_seq
                    WHERE s.user_id = d.user_id
                      AND s.item_id = d.item_id
                      AND s.kind = 'reminder'
                      AND s.status = 'sent'
                      AND s.id <> d.id
                      AND s.occurrence_key LIKE split_part(d.occurrence_key, '#', 1) || '#overdue:%'
                )
            ELSE NULL
        END AS last_overdue_sent_at";

/// Источники [`NoticeRow`]: доставка, задача, список, получатель, household.
pub(crate) const NOTICE_ROW_FROM: &str = "FROM notification_deliveries d
     LEFT JOIN items i ON i.id = d.item_id
     LEFT JOIN lists l ON l.id = i.list_id
     LEFT JOIN users u ON u.id = d.user_id
     LEFT JOIN households h ON h.id = d.household_id";

/// Запись доставки с текущим состоянием связанных строк.
#[derive(Debug, FromRow)]
pub(crate) struct NoticeRow {
    pub id: Uuid,
    pub household_id: Uuid,
    pub user_id: Uuid,
    pub kind: NotificationKind,
    pub occurrence_key: String,
    pub origin_key: Option<String>,
    /// Сообщение «😴 Напомню …», которое заменит snooze-доставка.
    pub replaces_message_id: Option<i64>,
    pub scheduled_at: DateTime<Utc>,
    pub deferred: bool,
    pub batched: bool,
    pub created_at: DateTime<Utc>,
    pub item_id: Option<Uuid>,
    pub item_title: Option<String>,
    pub item_status: Option<ItemStatus>,
    pub item_priority: Option<ItemPriority>,
    pub item_deleted_at: Option<DateTime<Utc>>,
    pub item_due_at: Option<DateTime<Utc>>,
    pub item_due_date: Option<NaiveDate>,
    pub item_end_at: Option<DateTime<Utc>>,
    pub item_end_date: Option<NaiveDate>,
    pub item_assignee_user_id: Option<Uuid>,
    pub item_reminder_mode: Option<String>,
    pub item_reminder_offsets: Option<Vec<i32>>,
    pub item_remind_at: Option<DateTime<Utc>>,
    pub list_id: Option<Uuid>,
    pub list_kind: Option<String>,
    pub list_deleted_at: Option<DateTime<Utc>>,
    pub list_archived: Option<bool>,
    pub recipient_id: Option<Uuid>,
    pub recipient_deleted_at: Option<DateTime<Utc>>,
    pub recipient_household_id: Option<Uuid>,
    pub recipient_timezone: Option<String>,
    pub recipient_settings: Option<serde_json::Value>,
    pub telegram_user_id: Option<i64>,
    pub telegram_chat_id: Option<i64>,
    pub household_found: Option<Uuid>,
    pub household_deleted_at: Option<DateTime<Utc>>,
    pub household_timezone: Option<String>,
    pub has_active_snooze: bool,
    pub last_snooze_sent_at: Option<DateTime<Utc>>,
    pub last_overdue_sent_at: Option<DateTime<Utc>>,
}

/// Разобрать `items.reminder_mode` из БД (`NULL` и неизвестные значения → `Default`).
pub(crate) fn reminder_mode_from_db(raw: Option<&str>) -> ItemReminderMode {
    match raw {
        Some("mute") => ItemReminderMode::Mute,
        Some("custom") => ItemReminderMode::Custom,
        _ => ItemReminderMode::Default,
    }
}

/// Безопасно преобразовать `items.reminder_offsets` (`INTEGER[]`) в `Option<Vec<u16>>`;
/// пустой результат нормализуется в `None` (как в `items::row`).
pub(crate) fn reminder_offsets_from_db(raw: Option<&[i32]>) -> Option<Vec<u16>> {
    raw.and_then(|values| {
        let converted: Vec<u16> = values
            .iter()
            .filter_map(|&value| u16::try_from(value).ok())
            .collect();
        (!converted.is_empty()).then_some(converted)
    })
}

/// Эффективные смещения timed-напоминаний для элемента с учётом `Custom` и
/// типа списка (`Tasks` vs `Events`).
pub(crate) fn effective_offsets(
    mode: ItemReminderMode,
    custom_offsets: Option<&[u16]>,
    settings: &NotificationSettings,
    is_event: bool,
) -> Vec<u16> {
    if mode == ItemReminderMode::Custom
        && let Some(offsets) = custom_offsets
        && !offsets.is_empty()
    {
        return offsets.to_vec();
    }
    if is_event {
        settings.effective_event_offsets()
    } else {
        settings.effective_task_offsets()
    }
}

/// Проходит ли элемент через порог `reminder_min_priority` (для событий не
/// применяется; режим `Custom` перекрывает порог).
pub(crate) fn priority_allows(
    is_task: bool,
    mode: ItemReminderMode,
    priority: ItemPriority,
    settings: &NotificationSettings,
) -> bool {
    !is_task || mode == ItemReminderMode::Custom || settings.reminder_min_priority.matches(priority)
}

/// Включено ли вседневное напоминание накануне (`#d1`).
pub(crate) fn all_day_eve_enabled(
    mode: ItemReminderMode,
    custom_offsets: Option<&[u16]>,
    settings: &NotificationSettings,
) -> bool {
    if mode == ItemReminderMode::Custom {
        custom_offsets.is_some_and(|offsets| offsets.iter().any(|&m| m >= 1440))
    } else {
        settings.all_day_eve_enabled
    }
}

impl NoticeRow {
    /// Пояс получателя, иначе household, иначе UTC.
    pub(crate) fn timezone(&self) -> Tz {
        resolved_timezone(
            self.recipient_timezone.as_deref(),
            self.household_timezone.as_deref(),
        )
    }

    /// Настройки получателя; у живого получателя они всегда есть.
    pub(crate) fn settings(&self) -> NotificationSettings {
        self.recipient_settings
            .as_ref()
            .map(NotificationSettings::from_settings)
            .unwrap_or_default()
    }

    /// Режим напоминаний элемента (`DB NULL` и неизвестные значения → `Default`).
    pub(crate) fn reminder_mode(&self) -> ItemReminderMode {
        reminder_mode_from_db(self.item_reminder_mode.as_deref())
    }

    /// Индивидуальные смещения напоминаний элемента в минутах.
    pub(crate) fn reminder_offsets(&self) -> Option<Vec<u16>> {
        reminder_offsets_from_db(self.item_reminder_offsets.as_deref())
    }

    /// Приоритет элемента (по умолчанию `Normal`).
    pub(crate) fn item_priority(&self) -> ItemPriority {
        self.item_priority.unwrap_or_default()
    }

    /// Является ли элемент событием.
    pub(crate) fn is_event(&self) -> bool {
        self.list_kind.as_deref() == Some("events")
    }

    /// Эффективные смещения timed-напоминаний для элемента с учётом `Custom` и
    /// типа списка (`Tasks` vs `Events`).
    pub(crate) fn effective_offsets(&self, settings: &NotificationSettings) -> Vec<u16> {
        let custom = self.reminder_offsets();
        effective_offsets(
            self.reminder_mode(),
            custom.as_deref(),
            settings,
            self.is_event(),
        )
    }

    /// Отложенное напоминание, а не напоминание о текущем вхождении срока.
    pub(crate) fn is_snooze(&self) -> bool {
        self.kind == NotificationKind::Snooze
    }

    /// Обходит ли доставка тихие часы при текущих настройках получателя.
    ///
    /// При включённом `urgent_bypass_quiet_hours` тихие часы обходят срочные
    /// (`Urgent`) напоминания, snooze (включая групповой) и одиночные
    /// назначения (`batched = false`). Сводки и массовые назначения
    /// (`batched = true`) тихие часы не обходят.
    pub(crate) fn bypasses_quiet_hours(&self, settings: &NotificationSettings) -> bool {
        settings.urgent_bypass_quiet_hours
            && self.item_priority == Some(ItemPriority::Urgent)
            && matches!(
                self.kind,
                NotificationKind::Reminder
                    | NotificationKind::Snooze
                    | NotificationKind::Assignment
            )
            && !(self.kind == NotificationKind::Assignment && self.batched)
    }

    /// Задача существует, открыта и имеет название.
    pub(crate) fn item_alive(&self) -> bool {
        self.item_id.is_some()
            && self.item_deleted_at.is_none()
            && self.item_status == Some(ItemStatus::Open)
            && self.item_title.is_some()
    }

    /// Для `at:<ts>` проверяет совпадение `item_remind_at` (разрешая отсутствие
    /// срока); для остальных ключей требует ровно один вид срока.
    pub(crate) fn item_valid(&self) -> bool {
        if let Some(ReminderKey::RemindAt { at }) = parse_reminder_key(&self.occurrence_key) {
            return self.item_alive() && self.item_remind_at == Some(at);
        }
        self.item_alive() && (self.item_due_at.is_some() ^ self.item_due_date.is_some())
    }

    /// Список существует и не удалён (архив допустим, например для назначения).
    fn list_exists(&self) -> bool {
        self.list_id.is_some() && self.list_deleted_at.is_none()
    }

    /// Список участвует в напоминаниях: задача или событие, не архив.
    fn list_visible(&self) -> bool {
        self.list_exists()
            && matches!(self.list_kind.as_deref(), Some("tasks" | "events"))
            && self.list_archived != Some(true)
    }

    /// Момент события вычисляется в поясе household: вседневные границы
    /// должны проходить одновременно для всех участников.
    fn household_timezone(&self) -> Tz {
        resolved_timezone(None, self.household_timezone.as_deref())
    }

    /// Событие уже прошло к текущему моменту.
    fn event_passed(&self, now: DateTime<Utc>) -> bool {
        self.is_event()
            && is_past(
                self.item_due_at,
                self.item_due_date,
                self.item_end_at,
                self.item_end_date,
                self.household_timezone(),
                now,
            )
    }

    /// Получатель существует, всё ещё в том же household и доступен в Telegram.
    pub(crate) fn recipient_alive(&self) -> bool {
        self.recipient_id.is_some()
            && self.recipient_deleted_at.is_none()
            && self.recipient_household_id == Some(self.household_id)
            && self.household_found.is_some()
            && self.household_deleted_at.is_none()
            && self.telegram_user_id.is_some()
            && self.telegram_chat_id.is_some()
    }

    /// Получатель напоминания всё ещё выбран по правилу
    /// исполнитель → участники: без исполнителя задача общая и напоминание
    /// получает каждый участник.
    fn recipient_selected(&self) -> bool {
        match self.item_assignee_user_id {
            Some(selected) => selected == self.user_id,
            None => true,
        }
    }

    /// Вседневное напоминание живёт в пределах своего окна доставки:
    /// - `at:<ts>` и timed / overdue-timed — всегда в окне;
    /// - `#d0` (и legacy `date:`) — день срока (или следующий при переносе
    ///   тихими часами через полночь, в т.ч. после сброса `deferred = false`
    ///   при повышении приоритета до `Urgent`);
    /// - `#d1` — накануне (или день срока при переносе через полночь);
    /// - вседневный `#overdue:` — пока `due_date < today`.
    fn in_window(&self, now: DateTime<Utc>, settings: &NotificationSettings) -> bool {
        let Some(key) = parse_reminder_key(&self.occurrence_key) else {
            return false;
        };
        let tz = self.timezone();
        let today = now.with_timezone(&tz).date_naive();
        let carried_across_midnight = self.deferred
            || (self.bypasses_quiet_hours(settings)
                && [self.scheduled_at, self.created_at, now]
                    .into_iter()
                    .any(|instant| in_overnight_quiet_ending_on(instant, tz, settings, today)));
        match key {
            ReminderKey::RemindAt { .. }
            | ReminderKey::TimedOffset { .. }
            | ReminderKey::LegacyTimed { .. }
            | ReminderKey::OverdueTimed { .. } => true,
            ReminderKey::AllDayInDay { due_date, .. } => {
                due_date == today
                    || (carried_across_midnight && due_date + Duration::days(1) == today)
            }
            ReminderKey::AllDayEve { due_date } => {
                due_date == today + Duration::days(1)
                    || (carried_across_midnight && due_date == today)
            }
            ReminderKey::OverdueAllDay { due_date, .. } => due_date < today,
        }
    }

    /// Запись больше не должна быть доставлена.
    pub(crate) fn is_stale(&self, now: DateTime<Utc>) -> bool {
        if !self.recipient_alive() {
            return true;
        }
        match self.kind {
            NotificationKind::Assignment => self.assignment_stale(),
            NotificationKind::Reminder | NotificationKind::Snooze => self.reminder_stale(now),
            NotificationKind::Digest => self.digest_stale(now),
        }
    }

    fn assignment_stale(&self) -> bool {
        !self.item_alive()
            || !self.list_exists()
            || !self.settings().assignment_enabled
            || self.item_assignee_user_id != Some(self.user_id)
    }

    fn reminder_stale(&self, now: DateTime<Utc>) -> bool {
        if !self.item_alive() || !self.list_visible() {
            return true;
        }
        let settings = self.settings();
        if !settings.reminders_enabled {
            return true;
        }
        // Напоминание о событии, которое тихие часы вынесли за его конец,
        // бесполезно: событие уже прошло (design, решение 8).
        if self.event_passed(now) {
            return true;
        }
        // Режим Mute отменяет и обычные напоминания, и ожидающие snooze.
        let mode = self.reminder_mode();
        if mode == ItemReminderMode::Mute {
            return true;
        }
        if self.is_snooze() {
            // Отложенное напоминание устаревает и когда задачу назначили
            // другому: исполнитель есть и это не получатель (design, решение 1).
            if matches!(self.item_assignee_user_id, Some(assignee) if assignee != self.user_id) {
                return true;
            }
            return self.origin_key.as_deref()
                != Some(snooze_origin(self.item_due_at, self.item_due_date).as_str());
        }
        if !self.item_valid() || !self.recipient_selected() {
            return true;
        }
        let Some(key) = parse_reminder_key(&self.occurrence_key) else {
            return true;
        };
        let is_task = self.list_kind.as_deref() == Some("tasks");
        let priority = self.item_priority();
        let priority_ok = priority_allows(is_task, mode, priority, &settings);

        match key {
            ReminderKey::TimedOffset { due_at, offset } => {
                self.item_due_at != Some(due_at)
                    || self.item_due_date.is_some()
                    || !priority_ok
                    || !self.effective_offsets(&settings).contains(&offset)
            }
            ReminderKey::LegacyTimed { due_at } => {
                self.item_due_at != Some(due_at) || self.item_due_date.is_some() || !priority_ok
            }
            ReminderKey::AllDayInDay { due_date, .. } => {
                self.item_due_date != Some(due_date)
                    || self.item_due_at.is_some()
                    || !priority_ok
                    || !self.in_window(now, &settings)
            }
            ReminderKey::AllDayEve { due_date } => {
                let custom = self.reminder_offsets();
                let eve_enabled = all_day_eve_enabled(mode, custom.as_deref(), &settings);
                self.item_due_date != Some(due_date)
                    || self.item_due_at.is_some()
                    || !priority_ok
                    || !eve_enabled
                    || !self.in_window(now, &settings)
            }
            ReminderKey::RemindAt { at } => self.item_remind_at != Some(at),
            ReminderKey::OverdueTimed { due_at, attempt } => {
                !is_task
                    || self.item_due_at != Some(due_at)
                    || self.item_due_date.is_some()
                    || !settings.overdue_repeat_enabled
                    || attempt > settings.overdue_repeat_max
                    || !settings.overdue_min_priority.matches(priority)
                    || self.has_active_snooze
                    || due_at >= now
            }
            ReminderKey::OverdueAllDay { due_date, attempt } => {
                !is_task
                    || self.item_due_date != Some(due_date)
                    || self.item_due_at.is_some()
                    || !settings.overdue_repeat_enabled
                    || attempt > settings.overdue_repeat_max
                    || !settings.overdue_min_priority.matches(priority)
                    || self.has_active_snooze
                    || !self.in_window(now, &settings)
            }
        }
    }

    /// Сводка актуальна, пока пользователь и household живы, соответствующий
    /// вид сводки включён, а день ключа соответствует текущему локальному дню
    /// получателя (или вчерашнему при `deferred`).
    fn digest_stale(&self, now: DateTime<Utc>) -> bool {
        let settings = self.settings();
        let Some(kind) = digest_kind(&self.occurrence_key) else {
            return true;
        };
        let enabled = match kind {
            DigestKind::Morning => settings.digest_enabled,
            DigestKind::Evening => settings.evening_digest_enabled,
            DigestKind::Manual => true,
        };
        if !enabled {
            return true;
        }
        let today = now.with_timezone(&self.timezone()).date_naive();
        let Some(day) = digest_key_date(&self.occurrence_key) else {
            return true;
        };
        day != today && !(self.deferred && day == today - Duration::days(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice_row(
        kind: NotificationKind,
        priority: Option<ItemPriority>,
        batched: bool,
    ) -> NoticeRow {
        let now = Utc::now();
        NoticeRow {
            id: Uuid::now_v7(),
            household_id: Uuid::now_v7(),
            user_id: Uuid::now_v7(),
            kind,
            occurrence_key: String::new(),
            origin_key: None,
            replaces_message_id: None,
            scheduled_at: now,
            deferred: false,
            batched,
            created_at: now,
            item_id: Some(Uuid::now_v7()),
            item_title: Some("Задача".into()),
            item_status: Some(ItemStatus::Open),
            item_priority: priority,
            item_deleted_at: None,
            item_due_at: Some(now),
            item_due_date: None,
            item_end_at: None,
            item_end_date: None,
            item_assignee_user_id: None,
            item_reminder_mode: None,
            item_reminder_offsets: None,
            item_remind_at: None,
            list_id: Some(Uuid::now_v7()),
            list_kind: Some("tasks".into()),
            list_deleted_at: None,
            list_archived: Some(false),
            recipient_id: Some(Uuid::now_v7()),
            recipient_deleted_at: None,
            recipient_household_id: None,
            recipient_timezone: None,
            recipient_settings: None,
            telegram_user_id: Some(1),
            telegram_chat_id: Some(1),
            household_found: Some(Uuid::now_v7()),
            household_deleted_at: None,
            household_timezone: Some("UTC".into()),
            has_active_snooze: false,
            last_snooze_sent_at: None,
            last_overdue_sent_at: None,
        }
    }

    #[test]
    fn urgent_bypass_matches_only_allowed_kinds_and_priorities() {
        let enabled = NotificationSettings {
            urgent_bypass_quiet_hours: true,
            ..NotificationSettings::default()
        };
        let disabled = NotificationSettings {
            urgent_bypass_quiet_hours: false,
            ..NotificationSettings::default()
        };

        // Разрешённые виды при Urgent и включённой опции.
        assert!(
            notice_row(
                NotificationKind::Reminder,
                Some(ItemPriority::Urgent),
                false
            )
            .bypasses_quiet_hours(&enabled)
        );
        assert!(
            notice_row(NotificationKind::Snooze, Some(ItemPriority::Urgent), false)
                .bypasses_quiet_hours(&enabled)
        );
        // Групповой срочный snooze тоже обходит тихие часы.
        assert!(
            notice_row(NotificationKind::Snooze, Some(ItemPriority::Urgent), true)
                .bypasses_quiet_hours(&enabled)
        );
        assert!(
            notice_row(
                NotificationKind::Assignment,
                Some(ItemPriority::Urgent),
                false
            )
            .bypasses_quiet_hours(&enabled)
        );

        // Запрещённые случаи: batched Assignment, Digest, не-Urgent, выключенная опция.
        assert!(
            !notice_row(
                NotificationKind::Assignment,
                Some(ItemPriority::Urgent),
                true
            )
            .bypasses_quiet_hours(&enabled)
        );
        assert!(
            !notice_row(NotificationKind::Digest, Some(ItemPriority::Urgent), false)
                .bypasses_quiet_hours(&enabled)
        );
        assert!(!notice_row(NotificationKind::Digest, None, false).bypasses_quiet_hours(&enabled));
        for priority in [
            Some(ItemPriority::High),
            Some(ItemPriority::Normal),
            Some(ItemPriority::Low),
            None,
        ] {
            assert!(
                !notice_row(NotificationKind::Reminder, priority, false)
                    .bypasses_quiet_hours(&enabled),
                "priority {priority:?} must not bypass quiet hours"
            );
        }
        assert!(
            !notice_row(
                NotificationKind::Reminder,
                Some(ItemPriority::Urgent),
                false
            )
            .bypasses_quiet_hours(&disabled)
        );
    }
}
