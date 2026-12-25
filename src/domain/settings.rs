//! Профиль и настройки пользователя.

use chrono::NaiveTime;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::error::DomainError;
use super::models::ItemPriority;
use super::recurrence::parse_timezone;
use super::validation::normalize_text;

/// Максимальная длина отображаемого имени.
pub const MAX_DISPLAY_NAME: usize = 64;
/// Минимальный lead time напоминания, минут.
pub const MIN_LEAD_MINUTES: u16 = 5;
/// Максимальный lead time напоминания, минут.
pub const MAX_LEAD_MINUTES: u16 = 1440;
/// Максимальное смещение напоминания, минут (7 дней).
pub const MAX_REMINDER_OFFSET_MINUTES: u16 = 10_080;
/// Максимальное количество смещений напоминания.
pub const MAX_REMINDER_OFFSETS: usize = 3;
/// Допустимые интервалы повтора просроченных задач, часов.
pub const ALLOWED_OVERDUE_REPEAT_HOURS: [u16; 3] = [4, 12, 24];
/// Максимальное количество повторов просроченных задач.
pub const MAX_OVERDUE_REPEAT: u8 = 3;
/// Время напоминания накануне вседневных задач/событий по умолчанию.
pub const DEFAULT_ALL_DAY_EVE_TIME: &str = "20:00";
/// Время вечерней сводки по умолчанию.
pub const DEFAULT_EVENING_DIGEST_TIME: &str = "20:00";
/// Ключ настроек уведомлений в `users.settings`.
pub const NOTIFICATIONS_KEY: &str = "notifications";

/// Часовой пояс по умолчанию: умолчание `admin household create` и формы
/// мастера в консоли.
pub const DEFAULT_TIMEZONE: &str = "Europe/Moscow";

/// Часовые пояса, которые бот предлагает при ошибке ввода.
pub const SUGGESTED_TIMEZONES: &[&str] = &[
    "Europe/Kaliningrad",
    "Europe/Moscow",
    "Europe/Samara",
    "Asia/Yekaterinburg",
    "Asia/Omsk",
    "Asia/Krasnoyarsk",
    "Asia/Irkutsk",
    "Asia/Yakutsk",
    "Asia/Vladivostok",
    "Asia/Magadan",
    "Asia/Kamchatka",
    "Europe/Kyiv",
    "Europe/Minsk",
    "Asia/Almaty",
    "Asia/Tbilisi",
    "Asia/Yerevan",
    "UTC",
];

/// Состав утренней сводки.
///
/// Неизвестное строковое значение разбирается как [`All`](Self::All), чтобы
/// откат и повторный выкат не сбрасывали остальные настройки.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DigestScope {
    /// Только задачи и события получателя.
    Mine,
    /// Задачи и события всей семьи.
    #[default]
    #[serde(other)]
    All,
}

/// Минимальный приоритет задачи для отправки напоминаний.
///
/// Неизвестное строковое значение разбирается как [`All`](Self::All), чтобы
/// откат и повторный выкат не сбрасывали остальные настройки.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReminderMinPriority {
    /// Обычный и выше.
    Normal,
    /// Высокий и выше.
    High,
    /// Только срочный.
    Urgent,
    /// Любой приоритет.
    #[default]
    #[serde(other)]
    All,
}

impl ReminderMinPriority {
    /// Проходит ли приоритет задачи через порог.
    pub fn matches(self, priority: ItemPriority) -> bool {
        match self {
            Self::All => true,
            Self::Normal => priority >= ItemPriority::Normal,
            Self::High => priority >= ItemPriority::High,
            Self::Urgent => priority == ItemPriority::Urgent,
        }
    }
}

/// Проверить и канонически отсортировать (по убыванию) список смещений
/// напоминания (`1..=3` уникальных значения в диапазоне `5..=10080` минут).
pub fn normalize_reminder_offsets(offsets: &[u16], field: &str) -> Result<Vec<u16>, DomainError> {
    if offsets.is_empty() || offsets.len() > MAX_REMINDER_OFFSETS {
        return Err(DomainError::Validation(format!(
            "{field} must contain between 1 and {MAX_REMINDER_OFFSETS} offsets"
        )));
    }
    for &offset in offsets {
        if !(MIN_LEAD_MINUTES..=MAX_REMINDER_OFFSET_MINUTES).contains(&offset) {
            return Err(DomainError::Validation(format!(
                "{field} values must be between {MIN_LEAD_MINUTES} and {MAX_REMINDER_OFFSET_MINUTES} minutes"
            )));
        }
    }
    let mut sorted = offsets.to_vec();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    if sorted.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(DomainError::Validation(format!(
            "{field} must not contain duplicate values"
        )));
    }
    Ok(sorted)
}

/// Настройки уведомлений одного пользователя.
///
/// Отсутствующие в JSON поля принимают значения по умолчанию, поэтому
/// добавление нового поля не требует миграции данных.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationSettings {
    /// Напоминания о сроках.
    pub reminders_enabled: bool,
    /// Утренняя сводка.
    pub digest_enabled: bool,
    /// Уведомления о назначении.
    pub assignment_enabled: bool,
    /// За сколько минут до срока напоминать.
    pub lead_minutes: u16,
    /// Смещения напоминаний для задач, минут (по убыванию; пусто в старом JSONB
    /// означает `[lead_minutes]`).
    pub task_reminder_offsets: Vec<u16>,
    /// Смещения напоминаний для событий, минут (пусто означает наследовать от задач).
    pub event_reminder_offsets: Vec<u16>,
    /// Напоминание накануне вседневных задач и событий.
    pub all_day_eve_enabled: bool,
    /// Время напоминания накануне вседневных задач и событий, `HH:MM`.
    pub all_day_eve_time: String,
    /// Минимальный приоритет задачи для напоминаний.
    pub reminder_min_priority: ReminderMinPriority,
    /// Срочные задачи обходят тихие часы.
    pub urgent_bypass_quiet_hours: bool,
    /// Повторные напоминания по просроченным задачам.
    pub overdue_repeat_enabled: bool,
    /// Интервал повтора просроченных задач, часов (`4 | 12 | 24`).
    pub overdue_repeat_hours: u16,
    /// Максимальное количество повторов просроченной задачи (`1..=3`).
    pub overdue_repeat_max: u8,
    /// Минимальный приоритет задачи для повторов просроченных.
    pub overdue_min_priority: ReminderMinPriority,
    /// Время утренней сводки, `HH:MM`.
    pub digest_time: String,
    /// Состав утренней сводки: все в семье или только мои.
    pub digest_scope: DigestScope,
    /// Пропускать пустую утреннюю и вечернюю сводку.
    pub digest_skip_empty: bool,
    /// Сохранённый вид для утренней и ручной сводки.
    pub digest_view_id: Option<Uuid>,
    /// Вечерняя сводка на завтра.
    pub evening_digest_enabled: bool,
    /// Время вечерней сводки, `HH:MM`.
    pub evening_digest_time: String,
    /// Время напоминания о задачах на весь день, `HH:MM`.
    pub all_day_time: String,
    /// Тихие часы включены.
    pub quiet_hours_enabled: bool,
    /// Начало тихих часов, `HH:MM`.
    pub quiet_start: String,
    /// Конец тихих часов, `HH:MM`.
    pub quiet_end: String,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            reminders_enabled: true,
            digest_enabled: true,
            assignment_enabled: true,
            lead_minutes: 15,
            task_reminder_offsets: Vec::new(),
            event_reminder_offsets: Vec::new(),
            all_day_eve_enabled: false,
            all_day_eve_time: DEFAULT_ALL_DAY_EVE_TIME.into(),
            reminder_min_priority: ReminderMinPriority::All,
            urgent_bypass_quiet_hours: false,
            overdue_repeat_enabled: false,
            overdue_repeat_hours: 24,
            overdue_repeat_max: MAX_OVERDUE_REPEAT,
            overdue_min_priority: ReminderMinPriority::All,
            digest_time: "08:30".into(),
            digest_scope: DigestScope::All,
            digest_skip_empty: false,
            digest_view_id: None,
            evening_digest_enabled: false,
            evening_digest_time: DEFAULT_EVENING_DIGEST_TIME.into(),
            all_day_time: "09:00".into(),
            quiet_hours_enabled: true,
            quiet_start: "22:00".into(),
            quiet_end: "08:00".into(),
        }
    }
}

impl NotificationSettings {
    /// Прочитать настройки из `users.settings`; повреждённые и не проходящие
    /// [`validate`](Self::validate) значения заменяются настройками по
    /// умолчанию целиком.
    pub fn from_settings(settings: &Value) -> Self {
        settings
            .get(NOTIFICATIONS_KEY)
            .and_then(|value| serde_json::from_value::<Self>(value.clone()).ok())
            .filter(|parsed| parsed.validate().is_ok())
            .unwrap_or_default()
    }

    /// Эффективные смещения напоминаний для задач (по убыванию).
    pub fn effective_task_offsets(&self) -> Vec<u16> {
        if self.task_reminder_offsets.is_empty() {
            vec![self.lead_minutes]
        } else {
            let mut offsets = self.task_reminder_offsets.clone();
            offsets.sort_unstable_by(|a, b| b.cmp(a));
            offsets
        }
    }

    /// Эффективные смещения напоминаний для событий (по убыванию).
    pub fn effective_event_offsets(&self) -> Vec<u16> {
        if self.event_reminder_offsets.is_empty() {
            self.effective_task_offsets()
        } else {
            let mut offsets = self.event_reminder_offsets.clone();
            offsets.sort_unstable_by(|a, b| b.cmp(a));
            offsets
        }
    }

    /// Нормализовать представление для ответа API: заполнить
    /// `task_reminder_offsets` из эффективных смещений и отсортировать
    /// `event_reminder_offsets` по убыванию (сохраняя `[]` при наследовании).
    pub fn normalized(mut self) -> Self {
        self.task_reminder_offsets = self.effective_task_offsets();
        self.event_reminder_offsets
            .sort_unstable_by(|a, b| b.cmp(a));
        self
    }

    /// Проверить значения.
    ///
    /// Расхождение между legacy `lead_minutes` и `task_reminder_offsets` не
    /// считается ошибкой ради безопасного цикла отката `0033 → 0032 → 0033`.
    pub fn validate(&self) -> Result<(), DomainError> {
        if !(MIN_LEAD_MINUTES..=MAX_LEAD_MINUTES).contains(&self.lead_minutes) {
            return Err(DomainError::Validation(format!(
                "lead time must be between {MIN_LEAD_MINUTES} and {MAX_LEAD_MINUTES} minutes"
            )));
        }
        if !self.task_reminder_offsets.is_empty() {
            normalize_reminder_offsets(&self.task_reminder_offsets, "task_reminder_offsets")?;
        }
        if !self.event_reminder_offsets.is_empty() {
            normalize_reminder_offsets(&self.event_reminder_offsets, "event_reminder_offsets")?;
        }
        if !ALLOWED_OVERDUE_REPEAT_HOURS.contains(&self.overdue_repeat_hours) {
            return Err(DomainError::Validation(
                "overdue_repeat_hours must be one of 4, 12, 24".into(),
            ));
        }
        if !(1..=MAX_OVERDUE_REPEAT).contains(&self.overdue_repeat_max) {
            return Err(DomainError::Validation(format!(
                "overdue_repeat_max must be between 1 and {MAX_OVERDUE_REPEAT}"
            )));
        }
        parse_hhmm(&self.digest_time, "digest time")?;
        parse_hhmm(&self.all_day_time, "all-day reminder time")?;
        parse_hhmm(&self.all_day_eve_time, "all-day eve reminder time")?;
        parse_hhmm(&self.evening_digest_time, "evening digest time")?;
        let start = parse_hhmm(&self.quiet_start, "quiet hours start")?;
        let end = parse_hhmm(&self.quiet_end, "quiet hours end")?;
        if start == end {
            return Err(DomainError::Validation(
                "quiet hours start and end must differ".into(),
            ));
        }
        Ok(())
    }
}

/// Частичное обновление настроек уведомлений.
#[derive(Debug, Clone, Default)]
pub struct NotificationSettingsUpdate {
    /// Напоминания.
    pub reminders_enabled: Option<bool>,
    /// Утренняя сводка.
    pub digest_enabled: Option<bool>,
    /// Уведомления о назначении.
    pub assignment_enabled: Option<bool>,
    /// Lead time, минут.
    pub lead_minutes: Option<u16>,
    /// Смещения напоминаний для задач, минут.
    pub task_reminder_offsets: Option<Vec<u16>>,
    /// Смещения напоминаний для событий (`Some(vec![])` сбрасывает к наследованию).
    pub event_reminder_offsets: Option<Vec<u16>>,
    /// Напоминание накануне вседневных задач и событий.
    pub all_day_eve_enabled: Option<bool>,
    /// Время напоминания накануне вседневных задач и событий.
    pub all_day_eve_time: Option<String>,
    /// Минимальный приоритет задачи для напоминаний.
    pub reminder_min_priority: Option<ReminderMinPriority>,
    /// Срочные задачи обходят тихие часы.
    pub urgent_bypass_quiet_hours: Option<bool>,
    /// Повторные напоминания по просроченным задачам.
    pub overdue_repeat_enabled: Option<bool>,
    /// Интервал повтора просроченных задач, часов.
    pub overdue_repeat_hours: Option<u16>,
    /// Максимальное количество повторов просроченной задачи.
    pub overdue_repeat_max: Option<u8>,
    /// Минимальный приоритет задачи для повторов просроченных.
    pub overdue_min_priority: Option<ReminderMinPriority>,
    /// Время сводки.
    pub digest_time: Option<String>,
    /// Состав сводки.
    pub digest_scope: Option<DigestScope>,
    /// Пропускать пустую сводку.
    pub digest_skip_empty: Option<bool>,
    /// Сохранённый вид для сводки (`Some(None)` очищает).
    pub digest_view_id: Option<Option<Uuid>>,
    /// Вечерняя сводка на завтра.
    pub evening_digest_enabled: Option<bool>,
    /// Время вечерней сводки.
    pub evening_digest_time: Option<String>,
    /// Время напоминания о задачах на весь день.
    pub all_day_time: Option<String>,
    /// Тихие часы.
    pub quiet_hours_enabled: Option<bool>,
    /// Начало тихих часов.
    pub quiet_start: Option<String>,
    /// Конец тихих часов.
    pub quiet_end: Option<String>,
}

impl NotificationSettingsUpdate {
    /// Применить обновление к текущим настройкам и проверить результат.
    pub fn apply(
        self,
        mut current: NotificationSettings,
    ) -> Result<NotificationSettings, DomainError> {
        if let Some(value) = self.reminders_enabled {
            current.reminders_enabled = value;
        }
        if let Some(value) = self.digest_enabled {
            current.digest_enabled = value;
        }
        if let Some(value) = self.assignment_enabled {
            current.assignment_enabled = value;
        }
        match (self.lead_minutes, self.task_reminder_offsets) {
            (Some(lead), Some(offsets)) => {
                if !(MIN_LEAD_MINUTES..=MAX_LEAD_MINUTES).contains(&lead) {
                    return Err(DomainError::Validation(format!(
                        "lead time must be between {MIN_LEAD_MINUTES} and {MAX_LEAD_MINUTES} minutes"
                    )));
                }
                let normalized = normalize_reminder_offsets(&offsets, "task_reminder_offsets")?;
                let expected_lead = synced_lead_minutes(&normalized);
                if lead != expected_lead {
                    return Err(DomainError::Validation(format!(
                        "lead_minutes ({lead}) conflicts with task_reminder_offsets (expected {expected_lead})"
                    )));
                }
                current.task_reminder_offsets = normalized;
                current.lead_minutes = expected_lead;
            }
            (Some(lead), None) => {
                if !(MIN_LEAD_MINUTES..=MAX_LEAD_MINUTES).contains(&lead) {
                    return Err(DomainError::Validation(format!(
                        "lead time must be between {MIN_LEAD_MINUTES} and {MAX_LEAD_MINUTES} minutes"
                    )));
                }
                current.lead_minutes = lead;
                current.task_reminder_offsets = vec![lead];
            }
            (None, Some(offsets)) => {
                let normalized = normalize_reminder_offsets(&offsets, "task_reminder_offsets")?;
                current.lead_minutes = synced_lead_minutes(&normalized);
                current.task_reminder_offsets = normalized;
            }
            (None, None) => {
                let effective = current.effective_task_offsets();
                current.lead_minutes = synced_lead_minutes(&effective);
                current.task_reminder_offsets = effective;
            }
        }
        if let Some(offsets) = self.event_reminder_offsets {
            current.event_reminder_offsets = if offsets.is_empty() {
                Vec::new()
            } else {
                normalize_reminder_offsets(&offsets, "event_reminder_offsets")?
            };
        } else if !current.event_reminder_offsets.is_empty() {
            current
                .event_reminder_offsets
                .sort_unstable_by(|a, b| b.cmp(a));
        }
        if let Some(value) = self.all_day_eve_enabled {
            current.all_day_eve_enabled = value;
        }
        if let Some(value) = self.all_day_eve_time {
            current.all_day_eve_time = normalize_hhmm(&value, "all-day eve reminder time")?;
        }
        if let Some(value) = self.reminder_min_priority {
            current.reminder_min_priority = value;
        }
        if let Some(value) = self.urgent_bypass_quiet_hours {
            current.urgent_bypass_quiet_hours = value;
        }
        if let Some(value) = self.overdue_repeat_enabled {
            current.overdue_repeat_enabled = value;
        }
        if let Some(value) = self.overdue_repeat_hours {
            current.overdue_repeat_hours = value;
        }
        if let Some(value) = self.overdue_repeat_max {
            current.overdue_repeat_max = value;
        }
        if let Some(value) = self.overdue_min_priority {
            current.overdue_min_priority = value;
        }
        if let Some(value) = self.digest_time {
            current.digest_time = normalize_hhmm(&value, "digest time")?;
        }
        if let Some(value) = self.digest_scope {
            current.digest_scope = value;
        }
        if let Some(value) = self.digest_skip_empty {
            current.digest_skip_empty = value;
        }
        if let Some(value) = self.digest_view_id {
            current.digest_view_id = value;
        }
        if let Some(value) = self.evening_digest_enabled {
            current.evening_digest_enabled = value;
        }
        if let Some(value) = self.evening_digest_time {
            current.evening_digest_time = normalize_hhmm(&value, "evening digest time")?;
        }
        if let Some(value) = self.all_day_time {
            current.all_day_time = normalize_hhmm(&value, "all-day reminder time")?;
        }
        if let Some(value) = self.quiet_hours_enabled {
            current.quiet_hours_enabled = value;
        }
        if let Some(value) = self.quiet_start {
            current.quiet_start = normalize_hhmm(&value, "quiet hours start")?;
        }
        if let Some(value) = self.quiet_end {
            current.quiet_end = normalize_hhmm(&value, "quiet hours end")?;
        }
        current.validate()?;
        Ok(current)
    }
}

fn synced_lead_minutes(offsets: &[u16]) -> u16 {
    offsets
        .iter()
        .copied()
        .min()
        .unwrap_or(15)
        .clamp(MIN_LEAD_MINUTES, MAX_LEAD_MINUTES)
}

/// Изменение профиля пользователя.
#[derive(Debug, Clone, Default)]
pub struct ProfileUpdate {
    /// Новое отображаемое имя.
    pub display_name: Option<String>,
    /// Личный часовой пояс: `Some(None)` сбрасывает его на пояс household.
    pub timezone: Option<Option<String>>,
    /// Настройки уведомлений.
    pub notifications: Option<NotificationSettingsUpdate>,
}

/// Нормализовать и проверить отображаемое имя.
pub fn normalize_display_name(value: &str) -> Result<String, DomainError> {
    normalize_text(value, MAX_DISPLAY_NAME, "display name")
}

/// Проверить IANA-идентификатор часового пояса.
pub fn validate_timezone(value: &str) -> Result<String, DomainError> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 64 {
        return Err(DomainError::Validation(
            "timezone must be a valid IANA identifier of at most 64 characters".into(),
        ));
    }
    parse_timezone(value)?;
    Ok(value.to_owned())
}

/// Разобрать время `HH:MM`.
pub fn parse_hhmm(value: &str, field: &str) -> Result<NaiveTime, DomainError> {
    let valid_shape = value.len() == 5
        && value.as_bytes()[2] == b':'
        && value
            .bytes()
            .enumerate()
            .all(|(index, byte)| index == 2 || byte.is_ascii_digit());
    if !valid_shape {
        return Err(DomainError::Validation(format!(
            "{field} must be in HH:MM format"
        )));
    }
    NaiveTime::parse_from_str(value, "%H:%M")
        .map_err(|_| DomainError::Validation(format!("{field} must be in HH:MM format")))
}

fn normalize_hhmm(value: &str, field: &str) -> Result<String, DomainError> {
    let value = value.trim();
    parse_hhmm(value, field)?;
    Ok(value.to_owned())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn defaults_match_the_specification() {
        let settings = NotificationSettings::default();
        assert_eq!(settings.lead_minutes, 15);
        assert_eq!(settings.digest_time, "08:30");
        assert_eq!(settings.all_day_time, "09:00");
        assert_eq!(settings.quiet_start, "22:00");
        assert_eq!(settings.quiet_end, "08:00");
        assert!(settings.task_reminder_offsets.is_empty());
        assert_eq!(settings.effective_task_offsets(), vec![15]);
        assert!(settings.event_reminder_offsets.is_empty());
        assert_eq!(settings.effective_event_offsets(), vec![15]);
        assert!(!settings.all_day_eve_enabled);
        assert_eq!(settings.all_day_eve_time, DEFAULT_ALL_DAY_EVE_TIME);
        assert_eq!(settings.reminder_min_priority, ReminderMinPriority::All);
        assert!(!settings.urgent_bypass_quiet_hours);
        assert!(!settings.overdue_repeat_enabled);
        assert_eq!(settings.overdue_repeat_hours, 24);
        assert_eq!(settings.overdue_repeat_max, MAX_OVERDUE_REPEAT);
        assert_eq!(settings.overdue_min_priority, ReminderMinPriority::All);
        assert!(!settings.digest_skip_empty);
        assert_eq!(settings.digest_view_id, None);
        assert!(!settings.evening_digest_enabled);
        assert_eq!(settings.evening_digest_time, DEFAULT_EVENING_DIGEST_TIME);
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn reminder_min_priority_matches_thresholds() {
        use crate::domain::models::ItemPriority;

        assert!(ReminderMinPriority::All.matches(ItemPriority::Low));
        assert!(ReminderMinPriority::All.matches(ItemPriority::Normal));
        assert!(ReminderMinPriority::All.matches(ItemPriority::High));
        assert!(ReminderMinPriority::All.matches(ItemPriority::Urgent));

        assert!(!ReminderMinPriority::Normal.matches(ItemPriority::Low));
        assert!(ReminderMinPriority::Normal.matches(ItemPriority::Normal));
        assert!(ReminderMinPriority::Normal.matches(ItemPriority::High));
        assert!(ReminderMinPriority::Normal.matches(ItemPriority::Urgent));

        assert!(!ReminderMinPriority::High.matches(ItemPriority::Low));
        assert!(!ReminderMinPriority::High.matches(ItemPriority::Normal));
        assert!(ReminderMinPriority::High.matches(ItemPriority::High));
        assert!(ReminderMinPriority::High.matches(ItemPriority::Urgent));

        assert!(!ReminderMinPriority::Urgent.matches(ItemPriority::Low));
        assert!(!ReminderMinPriority::Urgent.matches(ItemPriority::Normal));
        assert!(!ReminderMinPriority::Urgent.matches(ItemPriority::High));
        assert!(ReminderMinPriority::Urgent.matches(ItemPriority::Urgent));

        for (variant, expected) in [
            (ReminderMinPriority::All, "all"),
            (ReminderMinPriority::Normal, "normal"),
            (ReminderMinPriority::High, "high"),
            (ReminderMinPriority::Urgent, "urgent"),
        ] {
            let serialized = serde_json::to_value(variant).expect("serialize min priority");
            assert_eq!(serialized, json!(expected));
            let deserialized: ReminderMinPriority =
                serde_json::from_value(serialized).expect("deserialize min priority");
            assert_eq!(deserialized, variant);
        }
    }

    #[test]
    fn effective_offsets_and_api_normalization() {
        let legacy = NotificationSettings::from_settings(&json!({
            "notifications": { "lead_minutes": 60 }
        }));
        assert!(legacy.task_reminder_offsets.is_empty());
        assert_eq!(legacy.effective_task_offsets(), vec![60]);
        assert_eq!(legacy.effective_event_offsets(), vec![60]);
        let normalized_legacy = legacy.normalized();
        assert_eq!(normalized_legacy.task_reminder_offsets, vec![60]);
        assert!(normalized_legacy.event_reminder_offsets.is_empty());

        let custom = NotificationSettings {
            task_reminder_offsets: vec![15, 1440, 60],
            event_reminder_offsets: vec![60, 10_080],
            ..NotificationSettings::default()
        };
        assert_eq!(custom.effective_task_offsets(), vec![1440, 60, 15]);
        assert_eq!(custom.effective_event_offsets(), vec![10_080, 60]);
        let normalized = custom.normalized();
        assert_eq!(normalized.task_reminder_offsets, vec![1440, 60, 15]);
        assert_eq!(normalized.event_reminder_offsets, vec![10_080, 60]);
    }

    #[test]
    fn task_reminder_offsets_validation_and_sorting() {
        for bad in [
            vec![],
            vec![4],
            vec![10_081],
            vec![60, 60],
            vec![15, 30, 60, 120],
        ] {
            let update = NotificationSettingsUpdate {
                task_reminder_offsets: Some(bad.clone()),
                ..Default::default()
            };
            assert!(
                update.apply(NotificationSettings::default()).is_err(),
                "must reject {bad:?}"
            );
        }

        let updated = NotificationSettingsUpdate {
            task_reminder_offsets: Some(vec![15, 10_080, 60]),
            ..Default::default()
        }
        .apply(NotificationSettings::default())
        .expect("valid offsets");
        assert_eq!(updated.task_reminder_offsets, vec![10_080, 60, 15]);
        assert_eq!(updated.lead_minutes, 15);
    }

    #[test]
    fn event_reminder_offsets_validation_and_reset() {
        for bad in [vec![4], vec![10_081], vec![60, 60], vec![15, 30, 60, 120]] {
            let update = NotificationSettingsUpdate {
                event_reminder_offsets: Some(bad.clone()),
                ..Default::default()
            };
            assert!(
                update.apply(NotificationSettings::default()).is_err(),
                "must reject {bad:?}"
            );
        }

        let set = NotificationSettingsUpdate {
            event_reminder_offsets: Some(vec![60, 1440]),
            ..Default::default()
        }
        .apply(NotificationSettings::default())
        .expect("valid event offsets");
        assert_eq!(set.event_reminder_offsets, vec![1440, 60]);
        assert_eq!(set.effective_event_offsets(), vec![1440, 60]);

        let reset = NotificationSettingsUpdate {
            event_reminder_offsets: Some(vec![]),
            ..Default::default()
        }
        .apply(set)
        .expect("empty resets event offsets to inherit");
        assert!(reset.event_reminder_offsets.is_empty());
        assert_eq!(reset.effective_event_offsets(), vec![15]);

        // Сброс event_reminder_offsets поверх пользовательских task_reminder_offsets наследует их.
        let with_custom_tasks = NotificationSettings {
            task_reminder_offsets: vec![1440, 60],
            event_reminder_offsets: vec![30],
            lead_minutes: 60,
            ..NotificationSettings::default()
        };
        let reset_custom = NotificationSettingsUpdate {
            event_reminder_offsets: Some(vec![]),
            ..Default::default()
        }
        .apply(with_custom_tasks)
        .expect("empty resets event offsets to inherit custom task offsets");
        assert!(reset_custom.event_reminder_offsets.is_empty());
        assert_eq!(reset_custom.effective_event_offsets(), vec![1440, 60]);
    }

    #[test]
    fn lead_minutes_sync_and_conflict_on_write() {
        let seven_days = NotificationSettingsUpdate {
            task_reminder_offsets: Some(vec![10_080]),
            ..Default::default()
        }
        .apply(NotificationSettings::default())
        .expect("7 days offset");
        assert_eq!(seven_days.task_reminder_offsets, vec![10_080]);
        assert_eq!(seven_days.lead_minutes, MAX_LEAD_MINUTES);

        let only_lead = NotificationSettingsUpdate {
            lead_minutes: Some(45),
            ..Default::default()
        }
        .apply(seven_days)
        .expect("lead only updates task_reminder_offsets");
        assert_eq!(only_lead.lead_minutes, 45);
        assert_eq!(only_lead.task_reminder_offsets, vec![45]);

        let matching_both = NotificationSettingsUpdate {
            lead_minutes: Some(15),
            task_reminder_offsets: Some(vec![60, 15]),
            ..Default::default()
        }
        .apply(NotificationSettings::default())
        .expect("matching lead and offsets");
        assert_eq!(matching_both.lead_minutes, 15);
        assert_eq!(matching_both.task_reminder_offsets, vec![60, 15]);

        let matching_clamped = NotificationSettingsUpdate {
            lead_minutes: Some(1440),
            task_reminder_offsets: Some(vec![10_080]),
            ..Default::default()
        }
        .apply(NotificationSettings::default())
        .expect("matching clamped lead and 7d offset");
        assert_eq!(matching_clamped.lead_minutes, 1440);
        assert_eq!(matching_clamped.task_reminder_offsets, vec![10_080]);

        let conflicting = NotificationSettingsUpdate {
            lead_minutes: Some(30),
            task_reminder_offsets: Some(vec![60, 15]),
            ..Default::default()
        }
        .apply(NotificationSettings::default());
        assert!(matches!(conflicting, Err(DomainError::Validation(_))));

        let conflicting_clamped = NotificationSettingsUpdate {
            lead_minutes: Some(60),
            task_reminder_offsets: Some(vec![10_080]),
            ..Default::default()
        }
        .apply(NotificationSettings::default());
        assert!(matches!(
            conflicting_clamped,
            Err(DomainError::Validation(_))
        ));

        let out_of_range_lead_with_offsets = NotificationSettingsUpdate {
            lead_minutes: Some(10_080),
            task_reminder_offsets: Some(vec![10_080]),
            ..Default::default()
        }
        .apply(NotificationSettings::default());
        assert!(matches!(
            out_of_range_lead_with_offsets,
            Err(DomainError::Validation(_))
        ));
    }

    #[test]
    fn overdue_repeat_times_and_digest_view_validation() {
        for hours in ALLOWED_OVERDUE_REPEAT_HOURS {
            let updated = NotificationSettingsUpdate {
                overdue_repeat_hours: Some(hours),
                ..Default::default()
            }
            .apply(NotificationSettings::default())
            .expect("allowed repeat hours");
            assert_eq!(updated.overdue_repeat_hours, hours);
        }
        for bad in [0, 1, 6, 48] {
            let err = NotificationSettingsUpdate {
                overdue_repeat_hours: Some(bad),
                ..Default::default()
            }
            .apply(NotificationSettings::default());
            assert!(matches!(err, Err(DomainError::Validation(_))), "{bad}");
        }

        for max in 1..=MAX_OVERDUE_REPEAT {
            let updated = NotificationSettingsUpdate {
                overdue_repeat_max: Some(max),
                ..Default::default()
            }
            .apply(NotificationSettings::default())
            .expect("allowed repeat max");
            assert_eq!(updated.overdue_repeat_max, max);
        }
        for bad in [0, 4] {
            let err = NotificationSettingsUpdate {
                overdue_repeat_max: Some(bad),
                ..Default::default()
            }
            .apply(NotificationSettings::default());
            assert!(matches!(err, Err(DomainError::Validation(_))), "{bad}");
        }

        let view_id = uuid::Uuid::now_v7();
        let updated = NotificationSettingsUpdate {
            all_day_eve_enabled: Some(true),
            all_day_eve_time: Some(" 19:30 ".into()),
            evening_digest_enabled: Some(true),
            evening_digest_time: Some(" 21:15 ".into()),
            digest_view_id: Some(Some(view_id)),
            ..Default::default()
        }
        .apply(NotificationSettings::default())
        .expect("valid times and view");
        assert!(updated.all_day_eve_enabled);
        assert_eq!(updated.all_day_eve_time, "19:30");
        assert!(updated.evening_digest_enabled);
        assert_eq!(updated.evening_digest_time, "21:15");
        assert_eq!(updated.digest_view_id, Some(view_id));

        let cleared = NotificationSettingsUpdate {
            digest_view_id: Some(None),
            ..Default::default()
        }
        .apply(updated)
        .expect("clear digest view");
        assert_eq!(cleared.digest_view_id, None);

        assert!(
            NotificationSettingsUpdate {
                all_day_eve_time: Some("25:00".into()),
                ..Default::default()
            }
            .apply(NotificationSettings::default())
            .is_err()
        );
        assert!(
            NotificationSettingsUpdate {
                evening_digest_time: Some("8:00".into()),
                ..Default::default()
            }
            .apply(NotificationSettings::default())
            .is_err()
        );
    }

    #[test]
    fn rollback_0033_0032_0033_divergent_lead_and_unknown_priority_do_not_reset_settings() {
        let settings = NotificationSettings::from_settings(&json!({
            "notifications": {
                "lead_minutes": 60,
                "task_reminder_offsets": [10080, 1440],
                "reminder_min_priority": "critical",
                "overdue_min_priority": "extreme",
                "digest_time": "07:45",
                "evening_digest_enabled": true,
                "evening_digest_time": "21:00"
            }
        }));
        assert_eq!(settings.lead_minutes, 60);
        assert_eq!(settings.task_reminder_offsets, vec![10_080, 1440]);
        assert_eq!(settings.reminder_min_priority, ReminderMinPriority::All);
        assert_eq!(settings.overdue_min_priority, ReminderMinPriority::All);
        assert_eq!(settings.digest_time, "07:45");
        assert!(settings.evening_digest_enabled);
        assert_eq!(settings.evening_digest_time, "21:00");
        assert!(settings.validate().is_ok());

        // Обновление стороннего поля поверх расходящихся rollback-настроек (lead_minutes: None,
        // task_reminder_offsets: None) не падает и синхронизирует lead_minutes с offsets.
        let updated = NotificationSettingsUpdate {
            digest_skip_empty: Some(true),
            ..Default::default()
        }
        .apply(settings)
        .expect("unrelated update over divergent rollback settings");
        assert!(updated.digest_skip_empty);
        assert_eq!(updated.task_reminder_offsets, vec![10_080, 1440]);
        assert_eq!(updated.lead_minutes, 1440);
    }

    #[test]
    fn partial_json_falls_back_to_defaults() {
        let settings = NotificationSettings::from_settings(
            &json!({"notifications": {"lead_minutes": 60, "extra": true}}),
        );
        assert_eq!(settings.lead_minutes, 60);
        assert_eq!(settings.digest_time, "08:30");
        assert_eq!(
            NotificationSettings::from_settings(&json!({})),
            NotificationSettings::default()
        );
        assert_eq!(
            NotificationSettings::from_settings(&json!({"notifications": "broken"})),
            NotificationSettings::default()
        );
    }

    #[test]
    fn digest_scope_defaults_to_all_without_the_field() {
        assert_eq!(
            NotificationSettings::default().digest_scope,
            DigestScope::All
        );
        let settings = NotificationSettings::from_settings(
            &json!({"notifications": {"lead_minutes": 60, "digest_time": "07:45"}}),
        );
        assert_eq!(settings.digest_scope, DigestScope::All);
        assert_eq!(settings.lead_minutes, 60);
        assert_eq!(settings.digest_time, "07:45");
    }

    #[test]
    fn digest_scope_mine_round_trips() {
        let settings = NotificationSettings::from_settings(
            &json!({"notifications": {"digest_scope": "mine"}}),
        );
        assert_eq!(settings.digest_scope, DigestScope::Mine);
        assert_eq!(
            serde_json::to_value(DigestScope::Mine).expect("json"),
            json!("mine")
        );
        assert_eq!(
            serde_json::to_value(DigestScope::All).expect("json"),
            json!("all")
        );
    }

    #[test]
    fn unknown_digest_scope_keeps_other_fields() {
        let settings = NotificationSettings::from_settings(&json!({
            "notifications": {
                "digest_scope": "family",
                "lead_minutes": 60,
                "digest_time": "07:45"
            }
        }));
        assert_eq!(settings.digest_scope, DigestScope::All);
        assert_eq!(settings.lead_minutes, 60);
        assert_eq!(settings.digest_time, "07:45");
    }

    #[test]
    fn stored_values_failing_validation_fall_back_to_defaults() {
        assert_eq!(
            NotificationSettings::from_settings(&json!({"notifications": {"lead_minutes": 0}})),
            NotificationSettings::default()
        );
    }

    #[test]
    fn lead_time_is_bounded() {
        for lead in [0, 4, 1441] {
            let update = NotificationSettingsUpdate {
                lead_minutes: Some(lead),
                ..Default::default()
            };
            assert!(update.apply(NotificationSettings::default()).is_err());
        }
        for lead in [5, 60, 1440] {
            let update = NotificationSettingsUpdate {
                lead_minutes: Some(lead),
                ..Default::default()
            };
            assert_eq!(
                update
                    .apply(NotificationSettings::default())
                    .expect("valid lead")
                    .lead_minutes,
                lead
            );
        }
    }

    #[test]
    fn times_require_hh_mm() {
        for value in ["8:30", "24:00", "08:60", "0830", "08:3x", "", " 08:30"] {
            assert!(parse_hhmm(value, "time").is_err(), "{value:?}");
        }
        assert!(parse_hhmm("00:00", "time").is_ok());
        assert!(parse_hhmm("23:59", "time").is_ok());
    }

    #[test]
    fn quiet_hours_must_not_be_empty() {
        let update = NotificationSettingsUpdate {
            quiet_start: Some("22:00".into()),
            quiet_end: Some("22:00".into()),
            ..Default::default()
        };
        assert!(update.apply(NotificationSettings::default()).is_err());
    }

    #[test]
    fn timezone_must_be_iana() {
        assert_eq!(
            validate_timezone(" Europe/Moscow ").expect("valid"),
            "Europe/Moscow"
        );
        assert!(validate_timezone("Mars/Olympus").is_err());
        assert!(validate_timezone("").is_err());
        for suggestion in SUGGESTED_TIMEZONES {
            assert!(validate_timezone(suggestion).is_ok(), "{suggestion}");
        }
    }

    #[test]
    fn display_name_is_trimmed_and_bounded() {
        assert_eq!(normalize_display_name("  Мария ").expect("valid"), "Мария");
        assert!(normalize_display_name("   ").is_err());
        assert!(normalize_display_name(&"я".repeat(65)).is_err());
        assert!(normalize_display_name(&"я".repeat(64)).is_ok());
    }
}
