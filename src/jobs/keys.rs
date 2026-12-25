//! Ключи вхождения доставки.
//!
//! Ключ отличает одно вхождение (срок, день сводки) от следующего. Он попадает
//! в проверки планирования и в snooze-время, поэтому формат фиксирован.

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};

use crate::domain::settings::{MAX_OVERDUE_REPEAT, MAX_REMINDER_OFFSET_MINUTES, MIN_LEAD_MINUTES};

/// Ключ вхождения: срок в UTC с микросекундной точностью (legacy `0032` и база
/// для структурированных timed-ключей).
pub fn occurrence_key(due_at: DateTime<Utc>) -> String {
    due_at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// Ключ вхождения вседневной задачи: локальная дата срока (legacy `0032` и база
/// для структурированных all-day ключей).
pub fn all_day_occurrence_key(due_date: NaiveDate) -> String {
    format!("date:{due_date}")
}

/// Ключ timed-напоминания со смещением: `<rfc3339_utc>#m<offset>`.
pub fn timed_offset_occurrence_key(due_at: DateTime<Utc>, offset_minutes: u16) -> String {
    format!("{}#m{offset_minutes}", occurrence_key(due_at))
}

/// Ключ вседневного напоминания в день срока: `date:YYYY-MM-DD#d0`.
pub fn all_day_in_day_occurrence_key(due_date: NaiveDate) -> String {
    format!("{}#d0", all_day_occurrence_key(due_date))
}

/// Ключ вседневного напоминания накануне: `date:YYYY-MM-DD#d1`.
pub fn all_day_eve_occurrence_key(due_date: NaiveDate) -> String {
    format!("{}#d1", all_day_occurrence_key(due_date))
}

/// Ключ разового напоминания `remind_at`: `at:<rfc3339_utc>`.
pub fn remind_at_occurrence_key(at: DateTime<Utc>) -> String {
    format!("at:{}", occurrence_key(at))
}

/// Ключ повторного напоминания по просроченной timed-задаче:
/// `<rfc3339_utc>#overdue:<1..=3>`.
pub fn overdue_timed_occurrence_key(due_at: DateTime<Utc>, attempt: u8) -> String {
    format!("{}#overdue:{attempt}", occurrence_key(due_at))
}

/// Ключ повторного напоминания по просроченной вседневной задаче:
/// `date:YYYY-MM-DD#overdue:<1..=3>`.
pub fn overdue_all_day_occurrence_key(due_date: NaiveDate, attempt: u8) -> String {
    format!("{}#overdue:{attempt}", all_day_occurrence_key(due_date))
}

/// Ключ текущего вхождения срока: ровно один вид срока, иначе [`None`].
pub fn item_occurrence_key(
    due_at: Option<DateTime<Utc>>,
    due_date: Option<NaiveDate>,
) -> Option<String> {
    match (due_at, due_date) {
        (Some(due_at), None) => Some(occurrence_key(due_at)),
        (None, Some(due_date)) => Some(all_day_occurrence_key(due_date)),
        _ => None,
    }
}

/// Привязка snooze задачи без срока: отдельное вхождение, отличимое от `NULL`.
pub const NO_DUE_ORIGIN: &str = "no-due";

/// Привязка snooze к текущему вхождению срока; без срока — [`NO_DUE_ORIGIN`].
pub fn snooze_origin(due_at: Option<DateTime<Utc>>, due_date: Option<NaiveDate>) -> String {
    item_occurrence_key(due_at, due_date).unwrap_or_else(|| NO_DUE_ORIGIN.to_owned())
}

/// Вид сводки по ключу вхождения.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestKind {
    /// Утренняя сводка (`digest:YYYY-MM-DD`).
    Morning,
    /// Вечерняя сводка на завтра (`digest:YYYY-MM-DD#evening`).
    Evening,
    /// Сводка по запросу (`digest:YYYY-MM-DD#manual:<unix_ms>`).
    Manual,
}

/// Ключ вхождения утренней сводки: локальная дата получателя.
pub fn digest_occurrence_key(date: NaiveDate) -> String {
    format!("digest:{date}")
}

/// Ключ вхождения вечерней сводки: локальная дата доставки.
pub fn evening_digest_occurrence_key(date: NaiveDate) -> String {
    format!("digest:{date}#evening")
}

/// Разобрать вид сводки по ключу вхождения.
pub fn digest_kind(key: &str) -> Option<DigestKind> {
    let rest = key.strip_prefix("digest:")?;
    let (date, suffix) = match rest.split_once('#') {
        Some((date, suffix)) => (date, Some(suffix)),
        None => (rest, None),
    };
    parse_iso_date(date)?;
    match suffix {
        None => Some(DigestKind::Morning),
        Some("evening") => Some(DigestKind::Evening),
        Some("manual") => Some(DigestKind::Manual),
        Some(s) => s
            .strip_prefix("manual:")
            .filter(|ms| !ms.is_empty() && ms.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|ms| ms.parse::<i64>().ok())
            .map(|_| DigestKind::Manual),
    }
}

/// Дата из ключа сводки: `digest:YYYY-MM-DD`, `digest:YYYY-MM-DD#evening` или
/// `digest:YYYY-MM-DD#manual:<unix_ms>`.
pub(crate) fn digest_key_date(key: &str) -> Option<NaiveDate> {
    let key = key.strip_prefix("digest:")?;
    let date = key.split_once('#').map_or(key, |(date, _)| date);
    parse_iso_date(date)
}

/// Признак сводки по запросу: суффикс ключа начинается с `manual`.
pub(crate) fn digest_key_manual(key: &str) -> bool {
    key.split_once('#')
        .is_some_and(|(_, suffix)| suffix.starts_with("manual"))
}

/// Разобранный структурированный (или legacy `0032`) ключ напоминания.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReminderKey {
    /// Timed-смещение `<rfc3339_utc>#m<offset>`.
    TimedOffset {
        /// Срок вхождения.
        due_at: DateTime<Utc>,
        /// Смещение в минутах (`5..=10080`).
        offset: u16,
    },
    /// Legacy `0032` timed-ключ `<rfc3339_utc>`.
    LegacyTimed {
        /// Срок вхождения.
        due_at: DateTime<Utc>,
    },
    /// Вседневное напоминание в день срока: `date:YYYY-MM-DD#d0` или legacy
    /// `date:YYYY-MM-DD`.
    AllDayInDay {
        /// Дата срока.
        due_date: NaiveDate,
        /// `true`, если ключ в legacy-формате `0032` без `#d0`.
        legacy: bool,
    },
    /// Вседневное напоминание накануне: `date:YYYY-MM-DD#d1`.
    AllDayEve {
        /// Дата срока.
        due_date: NaiveDate,
    },
    /// Разовое напоминание `at:<rfc3339_utc>`.
    RemindAt {
        /// Момент напоминания.
        at: DateTime<Utc>,
    },
    /// Повтор по просроченной timed-задаче: `<rfc3339_utc>#overdue:<1..=3>`.
    OverdueTimed {
        /// Срок вхождения.
        due_at: DateTime<Utc>,
        /// Номер повтора (`1..=3`).
        attempt: u8,
    },
    /// Повтор по просроченной вседневной задаче:
    /// `date:YYYY-MM-DD#overdue:<1..=3>`.
    OverdueAllDay {
        /// Дата срока.
        due_date: NaiveDate,
        /// Номер повтора (`1..=3`).
        attempt: u8,
    },
}

/// Строго разобрать ключ напоминания (структурированный `0033` или legacy `0032`).
pub fn parse_reminder_key(key: &str) -> Option<ReminderKey> {
    if let Some(ts) = key.strip_prefix("at:") {
        if ts.contains('#') {
            return None;
        }
        let at = DateTime::parse_from_rfc3339(ts).ok()?.with_timezone(&Utc);
        return Some(ReminderKey::RemindAt { at });
    }

    let (base, suffix) = match key.split_once('#') {
        Some((base, suffix)) => (base, Some(suffix)),
        None => (key, None),
    };

    if let Some(date_str) = base.strip_prefix("date:") {
        let due_date = parse_iso_date(date_str)?;
        return match suffix {
            None => Some(ReminderKey::AllDayInDay {
                due_date,
                legacy: true,
            }),
            Some("d0") => Some(ReminderKey::AllDayInDay {
                due_date,
                legacy: false,
            }),
            Some("d1") => Some(ReminderKey::AllDayEve { due_date }),
            Some(s) => {
                let attempt = parse_overdue_suffix(s)?;
                Some(ReminderKey::OverdueAllDay { due_date, attempt })
            }
        };
    }

    let due_at = DateTime::parse_from_rfc3339(base).ok()?.with_timezone(&Utc);
    match suffix {
        None => Some(ReminderKey::LegacyTimed { due_at }),
        Some(s) => {
            if let Some(offset_str) = s.strip_prefix('m') {
                let offset = parse_offset_minutes(offset_str)?;
                return Some(ReminderKey::TimedOffset { due_at, offset });
            }
            let attempt = parse_overdue_suffix(s)?;
            Some(ReminderKey::OverdueTimed { due_at, attempt })
        }
    }
}

fn parse_iso_date(value: &str) -> Option<NaiveDate> {
    if value.len() != 10 {
        return None;
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
}

fn parse_offset_minutes(value: &str) -> Option<u16> {
    if value.is_empty() || value.starts_with('0') || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let offset = value.parse::<u16>().ok()?;
    (MIN_LEAD_MINUTES..=MAX_REMINDER_OFFSET_MINUTES)
        .contains(&offset)
        .then_some(offset)
}

fn parse_overdue_suffix(suffix: &str) -> Option<u8> {
    let attempt_str = suffix.strip_prefix("overdue:")?;
    if attempt_str.is_empty()
        || attempt_str.starts_with('0')
        || !attempt_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let attempt = attempt_str.parse::<u8>().ok()?;
    (1..=MAX_OVERDUE_REPEAT)
        .contains(&attempt)
        .then_some(attempt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn due() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 9, 12, 30, 0)
            .single()
            .expect("timed due")
    }

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 9).expect("all-day due")
    }

    #[test]
    fn item_occurrence_key_uses_the_timed_occurrence() {
        assert_eq!(
            item_occurrence_key(Some(due()), None),
            Some(occurrence_key(due()))
        );
    }

    #[test]
    fn item_occurrence_key_uses_the_all_day_occurrence() {
        assert_eq!(
            item_occurrence_key(None, Some(date())),
            Some(all_day_occurrence_key(date()))
        );
        assert_eq!(
            item_occurrence_key(None, Some(date())).as_deref(),
            Some("date:2026-11-09")
        );
    }

    #[test]
    fn item_occurrence_key_is_none_without_a_single_due() {
        assert_eq!(item_occurrence_key(None, None), None);
        assert_eq!(item_occurrence_key(Some(due()), Some(date())), None);
    }

    #[test]
    fn snooze_origin_falls_back_to_no_due() {
        assert_eq!(NO_DUE_ORIGIN, "no-due");
        assert_eq!(snooze_origin(Some(due()), None), occurrence_key(due()));
        assert_eq!(
            snooze_origin(None, Some(date())),
            all_day_occurrence_key(date())
        );
        assert_eq!(snooze_origin(None, None), NO_DUE_ORIGIN);
        assert_eq!(snooze_origin(Some(due()), Some(date())), NO_DUE_ORIGIN);
    }

    #[test]
    fn digest_key_date_parses_the_date_before_an_optional_suffix() {
        assert_eq!(digest_key_date("digest:2026-11-09"), Some(date()));
        assert_eq!(
            digest_key_date(&evening_digest_occurrence_key(date())),
            Some(date())
        );
        assert_eq!(
            digest_key_date("digest:2026-11-09#manual:1731234567890"),
            Some(date())
        );
        assert_eq!(digest_key_date("digest:2026-11-09#other:1"), Some(date()));
    }

    #[test]
    fn digest_key_date_rejects_a_malformed_date() {
        assert_eq!(digest_key_date("digest:2026-13-09"), None);
        assert_eq!(digest_key_date("date:2026-11-09"), None);
    }

    #[test]
    fn digest_key_manual_reads_the_suffix() {
        assert!(!digest_key_manual("digest:2026-11-09"));
        assert!(!digest_key_manual("digest:2026-11-09#evening"));
        assert!(digest_key_manual("digest:2026-11-09#manual:1731234567890"));
        assert!(!digest_key_manual("digest:2026-11-09#other:1"));
    }

    #[test]
    fn digest_kind_parses_morning_evening_and_manual_and_rejects_garbage() {
        assert_eq!(
            digest_kind(&digest_occurrence_key(date())),
            Some(DigestKind::Morning)
        );
        assert_eq!(
            digest_kind(&evening_digest_occurrence_key(date())),
            Some(DigestKind::Evening)
        );
        assert_eq!(
            digest_kind("digest:2026-11-09#manual:1731234567890"),
            Some(DigestKind::Manual)
        );
        assert_eq!(
            digest_kind("digest:2026-11-09#manual"),
            Some(DigestKind::Manual)
        );
        assert_eq!(digest_kind("digest:2026-11-09#other:1"), None);
        assert_eq!(digest_kind("digest:2026-11-09#manual:abc"), None);
        assert_eq!(digest_kind("digest:2026-11-09#evening:1"), None);
        assert_eq!(digest_kind("digest:2026-13-09"), None);
        assert_eq!(digest_kind("date:2026-11-09"), None);
    }

    #[test]
    fn parse_reminder_key_roundtrips_all_structured_and_legacy_formats() {
        assert_eq!(
            parse_reminder_key(&timed_offset_occurrence_key(due(), 15)),
            Some(ReminderKey::TimedOffset {
                due_at: due(),
                offset: 15,
            })
        );
        assert_eq!(
            parse_reminder_key(&timed_offset_occurrence_key(due(), 10_080)),
            Some(ReminderKey::TimedOffset {
                due_at: due(),
                offset: 10_080,
            })
        );
        assert_eq!(
            parse_reminder_key(&occurrence_key(due())),
            Some(ReminderKey::LegacyTimed { due_at: due() })
        );
        assert_eq!(
            parse_reminder_key(&all_day_in_day_occurrence_key(date())),
            Some(ReminderKey::AllDayInDay {
                due_date: date(),
                legacy: false,
            })
        );
        assert_eq!(
            parse_reminder_key(&all_day_occurrence_key(date())),
            Some(ReminderKey::AllDayInDay {
                due_date: date(),
                legacy: true,
            })
        );
        assert_eq!(
            parse_reminder_key(&all_day_eve_occurrence_key(date())),
            Some(ReminderKey::AllDayEve { due_date: date() })
        );
        assert_eq!(
            parse_reminder_key(&remind_at_occurrence_key(due())),
            Some(ReminderKey::RemindAt { at: due() })
        );
        for attempt in 1..=3 {
            assert_eq!(
                parse_reminder_key(&overdue_timed_occurrence_key(due(), attempt)),
                Some(ReminderKey::OverdueTimed {
                    due_at: due(),
                    attempt,
                })
            );
            assert_eq!(
                parse_reminder_key(&overdue_all_day_occurrence_key(date(), attempt)),
                Some(ReminderKey::OverdueAllDay {
                    due_date: date(),
                    attempt,
                })
            );
        }
    }

    #[test]
    fn parse_reminder_key_rejects_invalid_offsets_attempts_and_suffixes() {
        let base_timed = occurrence_key(due());
        let base_date = all_day_occurrence_key(date());
        let invalid = [
            format!("{base_timed}#m0"),
            format!("{base_timed}#m4"),
            format!("{base_timed}#m10081"),
            format!("{base_timed}#m015"),
            format!("{base_timed}#m+15"),
            format!("{base_timed}#m15#extra"),
            format!("{base_timed}#d0"),
            format!("{base_timed}#overdue:0"),
            format!("{base_timed}#overdue:4"),
            format!("{base_timed}#overdue:01"),
            format!("{base_timed}#overdue:1#x"),
            format!("{base_timed}#garbage"),
            format!("{base_date}#d2"),
            format!("{base_date}#m15"),
            format!("{base_date}#overdue:0"),
            format!("{base_date}#overdue:4"),
            format!("{base_date}#d0#extra"),
            format!("at:{base_timed}#m15"),
            "at:not-a-timestamp".to_owned(),
            "date:2026-13-09#d0".to_owned(),
            "date:2026-1-9#d0".to_owned(),
            "digest:2026-11-09".to_owned(),
            String::new(),
        ];
        for key in invalid {
            assert_eq!(parse_reminder_key(&key), None, "must reject {key:?}");
        }
    }
}
