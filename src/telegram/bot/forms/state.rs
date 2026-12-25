//! Применение значений к черновику: конечный автомат шагов формы.

use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, Utc};
use chrono_tz::Tz;

use crate::domain::models::{Field, ItemReminderMode};
use crate::domain::recurrence::resolve_local;
use crate::domain::settings::MAX_REMINDER_OFFSETS;
use crate::domain::validation::{
    MAX_NOTES, MAX_SUBTASKS, MAX_TAG, MAX_TAGS, MAX_TITLE, MAX_UNIT, sanitize,
};
use crate::telegram::ru;

use super::MAX_INPUT_QUANTITY;
use crate::telegram::bot::Ctx;
use crate::telegram::bot::model::{Choice, ItemDraft, RecurrenceDraft, Step, SubtaskDraft};

pub(super) fn today(ctx: &Ctx<'_>) -> NaiveDate {
    ctx.now.with_timezone(&ctx.tz).date_naive()
}

pub(super) fn apply_choice(
    draft: &mut ItemDraft,
    choice: Choice,
    today: NaiveDate,
) -> Result<(), String> {
    match choice {
        Choice::List(_) => {}
        Choice::DueToday => {
            draft.date = Some(today);
            draft.time = None;
        }
        Choice::DueTomorrow => {
            draft.date = Some(today + chrono::Duration::days(1));
            draft.time = None;
        }
        Choice::DueNone => {
            draft.date = None;
            draft.time = None;
        }
        Choice::EndNone => {
            draft.end_date = None;
            draft.end_time = None;
        }
        Choice::Priority(priority) => draft.priority = priority,
        Choice::Assignee(assignee) => draft.assignee = assignee,
        Choice::TagToggle(name) => {
            if let Some(position) = draft.tags.iter().position(|tag| *tag == name) {
                draft.tags.remove(position);
            } else if draft.tags.len() >= MAX_TAGS {
                return Err(format!("Можно не больше {MAX_TAGS} тегов."));
            } else {
                draft.tags.push(name);
            }
        }
        Choice::SubtaskToggle(index) => {
            if let Some(subtask) = draft.subtasks.get_mut(index) {
                subtask.done = !subtask.done;
            }
        }
        Choice::SubtaskRemove(index) => {
            if index < draft.subtasks.len() {
                draft.subtasks.remove(index);
            }
        }
        Choice::Freq(None) => draft.recurrence = None,
        Choice::Freq(Some(freq)) => {
            let anchor = draft.date.unwrap_or(today);
            let weekday = i16::try_from(anchor.weekday().number_from_monday()).unwrap_or(1);
            draft.recurrence = Some(RecurrenceDraft::new(freq, weekday));
        }
        Choice::Weekday(day) => {
            let rule = draft
                .recurrence
                .as_mut()
                .ok_or_else(|| "Сначала выберите, как часто повторять.".to_owned())?;
            if let Some(position) = rule.weekdays.iter().position(|d| *d == day) {
                if rule.weekdays.len() == 1 {
                    return Err("Выберите хотя бы один день недели.".to_owned());
                }
                rule.weekdays.remove(position);
            } else {
                rule.weekdays.push(day);
                rule.weekdays.sort_unstable();
            }
        }
        Choice::MonthRule(month_rule) => {
            if let Some(rule) = draft.recurrence.as_mut() {
                rule.month_rule = Some(month_rule);
            }
        }
        Choice::Interval(interval) => {
            if !(1..=365).contains(&interval) {
                return Err("Интервал — от 1 до 365.".to_owned());
            }
            if let Some(rule) = draft.recurrence.as_mut() {
                rule.interval = interval;
            }
        }
        Choice::Quantity(quantity) => draft.quantity = Some(quantity),
        Choice::Unit(unit) => draft.unit = Some(unit),
        Choice::Category(category_id) => {
            draft.category_id = category_id.map_or(Field::Null, Field::Value);
        }
        Choice::ReminderMode(mode) => {
            draft.reminder_mode = mode;
            match mode {
                ItemReminderMode::Mute => {
                    draft.reminder_offsets.clear();
                    draft.remind_at = None;
                }
                ItemReminderMode::Default => {
                    draft.reminder_offsets.clear();
                }
                ItemReminderMode::Custom => {}
            }
        }
        Choice::ReminderOffsetToggle(minutes) => {
            if draft.reminder_mode != ItemReminderMode::Custom {
                return Err("Сначала выберите режим «Свои пороги».".to_owned());
            }
            if let Some(position) = draft
                .reminder_offsets
                .iter()
                .position(|&value| value == minutes)
            {
                draft.reminder_offsets.remove(position);
            } else if draft.reminder_offsets.len() >= MAX_REMINDER_OFFSETS {
                return Err("Сначала уберите одно из трёх смещений.".to_owned());
            } else {
                draft.reminder_offsets.push(minutes);
                draft.reminder_offsets.sort_unstable_by(|a, b| b.cmp(a));
            }
        }
        Choice::RemindAtClear => {
            draft.remind_at = None;
        }
    }
    Ok(())
}

/// Разобрать и применить текстовый ввод точного времени напоминания (`Step::RemindAtText`).
///
/// Если введена дата без времени, подставляется `all_day_time` пользователя в его
/// часовом поясе. Время в прошлом или равное `now` отклоняется.
pub(super) fn apply_remind_at_text(
    draft: &mut ItemDraft,
    text: &str,
    all_day_time: NaiveTime,
    tz: Tz,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let cleaned = sanitize(text);
    let text = cleaned.trim();
    let today = now.with_timezone(&tz).date_naive();
    let parsed = ru::parse_due(text, today)
        .ok_or_else(|| format!("Не понял дату и время. {}", ru::DUE_HINT))?;
    let date = parsed.date.unwrap_or(today);
    let time = parsed.time.unwrap_or(all_day_time);
    let dt = resolve_local(tz, date, time)
        .map_err(|_| format!("Не понял дату и время. {}", ru::DUE_HINT))?;
    if dt <= now {
        return Err("Время напоминания должно быть в будущем.".to_owned());
    }
    draft.remind_at = Some(dt);
    Ok(())
}

pub(super) fn apply_text(
    step: Step,
    draft: &mut ItemDraft,
    text: &str,
    today: NaiveDate,
    now_time: chrono::NaiveTime,
) -> Result<(), String> {
    let cleaned = sanitize(text);
    let text = cleaned.trim();
    match step {
        Step::Title => {
            if text.is_empty() {
                return Err("Название не может быть пустым.".to_owned());
            }
            if text.chars().count() > MAX_TITLE {
                return Err(format!(
                    "Название слишком длинное: не больше {MAX_TITLE} символов."
                ));
            }
            draft.title = text.to_owned();
        }
        Step::DueText => {
            let parsed = ru::parse_due(text, today)
                .ok_or_else(|| format!("Не понял срок. {}", ru::DUE_HINT))?;
            let date = parsed.date.or(draft.date).unwrap_or(today);
            if date < today {
                return Err("Дата уже прошла.".to_owned());
            }
            if date == today && parsed.time.is_some_and(|time| time < now_time) {
                return Err("Это время сегодня уже прошло.".to_owned());
            }
            draft.date = Some(date);
            draft.time = parsed.time;
        }
        Step::EndText => {
            let parsed = ru::parse_due(text, today)
                .ok_or_else(|| format!("Не понял конец. {}", ru::END_HINT))?;
            // Время без даты всегда относится ко дню начала, поэтому прежняя
            // дата конца не сохраняется.
            draft.end_date = parsed.date;
            draft.end_time = parsed.time;
        }
        Step::NewTag => {
            let name = text.to_lowercase();
            if name.is_empty() || name.chars().count() > MAX_TAG {
                return Err(format!("Тег — от 1 до {MAX_TAG} символов."));
            }
            if !draft.tags.contains(&name) {
                if draft.tags.len() >= MAX_TAGS {
                    return Err(format!("Можно не больше {MAX_TAGS} тегов."));
                }
                draft.tags.push(name);
            }
        }
        Step::Subtasks => {
            if text.is_empty() || text.chars().count() > MAX_TITLE {
                return Err(format!("Подзадача — от 1 до {MAX_TITLE} символов."));
            }
            if draft.subtasks.len() >= MAX_SUBTASKS {
                return Err(format!("Можно не больше {MAX_SUBTASKS} подзадач."));
            }
            draft.subtasks.push(SubtaskDraft {
                title: text.to_owned(),
                done: false,
            });
        }
        Step::Interval => {
            let interval: i16 = text
                .parse()
                .ok()
                .filter(|value| (1..=365).contains(value))
                .ok_or_else(|| "Интервал — число от 1 до 365.".to_owned())?;
            if let Some(rule) = draft.recurrence.as_mut() {
                rule.interval = interval;
            }
        }
        Step::Quantity => {
            let quantity = ru::parse_number(text)
                .filter(|value| *value <= MAX_INPUT_QUANTITY)
                .ok_or_else(|| {
                    format!("Количество — число больше 0 и не больше {MAX_INPUT_QUANTITY}.")
                })?;
            draft.quantity = Some(quantity);
        }
        Step::Unit => {
            if text.chars().count() > MAX_UNIT {
                return Err(format!("Единица — не длиннее {MAX_UNIT} символов."));
            }
            draft.unit = (!text.is_empty()).then(|| text.to_owned());
        }
        Step::Notes => {
            if text == "-" {
                draft.notes = None;
            } else if text.chars().count() > MAX_NOTES {
                return Err(format!(
                    "Описание слишком длинное: не больше {MAX_NOTES} символов."
                ));
            } else {
                draft.notes = Some(text.to_owned());
            }
        }
        Step::List
        | Step::Due
        | Step::End
        | Step::Priority
        | Step::Assignee
        | Step::Tags
        | Step::Recurrence
        | Step::Weekdays
        | Step::MonthRule
        | Step::Category
        | Step::Reminder
        | Step::RemindAtText => {
            return Err("Здесь нужно нажать кнопку.".to_owned());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::NaiveTime;

    use crate::domain::models::RecurrenceFreq;

    use super::*;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).expect("date")
    }

    fn noon() -> NaiveTime {
        NaiveTime::from_hms_opt(12, 0, 0).expect("time")
    }

    #[test]
    fn title_is_validated() {
        let mut draft = ItemDraft::default();
        assert!(apply_text(Step::Title, &mut draft, "   ", date(2026, 10, 30), noon()).is_err());
        assert!(
            apply_text(
                Step::Title,
                &mut draft,
                &"я".repeat(201),
                date(2026, 10, 30),
                noon()
            )
            .is_err()
        );
        apply_text(
            Step::Title,
            &mut draft,
            " Молоко ",
            date(2026, 10, 30),
            noon(),
        )
        .expect("ok");
        assert_eq!(draft.title, "Молоко");
    }

    #[test]
    fn past_dates_and_times_are_rejected_in_russian() {
        let today = date(2026, 10, 30);
        let mut draft = ItemDraft::default();

        let error = apply_text(Step::DueText, &mut draft, "29.10", today, noon()).unwrap_err();
        assert_eq!(error, "Дата уже прошла.");
        let error =
            apply_text(Step::DueText, &mut draft, "сегодня 09:00", today, noon()).unwrap_err();
        assert_eq!(error, "Это время сегодня уже прошло.");
        let error =
            apply_text(Step::DueText, &mut draft, "когда-нибудь", today, noon()).unwrap_err();
        assert!(error.starts_with("Не понял срок."), "{error}");

        apply_text(Step::DueText, &mut draft, "завтра 09:00", today, noon()).expect("ok");
        assert_eq!(draft.date, Some(date(2026, 10, 31)));
        assert!(draft.time.is_some());
    }

    #[test]
    fn a_short_weekday_that_is_today_checks_the_time_like_today_does() {
        let tuesday = date(2026, 11, 3);
        let mut draft = ItemDraft::default();

        let error = apply_text(Step::DueText, &mut draft, "вт 9:00", tuesday, noon()).unwrap_err();
        assert_eq!(error, "Это время сегодня уже прошло.");
        assert_eq!(draft.date, None, "the past due must not be accepted");

        apply_text(Step::DueText, &mut draft, "вт 13:00", tuesday, noon()).expect("future time");
        assert_eq!(draft.date, Some(tuesday));
        assert_eq!(draft.time, chrono::NaiveTime::from_hms_opt(13, 0, 0));
    }

    #[test]
    fn tag_and_subtask_limits_have_clear_messages() {
        let today = date(2026, 10, 30);
        let mut draft = ItemDraft {
            tags: (0..MAX_TAGS).map(|n| format!("t{n}")).collect(),
            subtasks: (0..MAX_SUBTASKS)
                .map(|n| SubtaskDraft {
                    title: format!("s{n}"),
                    done: false,
                })
                .collect(),
            ..ItemDraft::default()
        };

        assert_eq!(
            apply_text(Step::NewTag, &mut draft, "лишний", today, noon()).unwrap_err(),
            "Можно не больше 10 тегов."
        );
        assert_eq!(
            apply_text(Step::Subtasks, &mut draft, "лишняя", today, noon()).unwrap_err(),
            "Можно не больше 50 подзадач."
        );
        assert_eq!(
            apply_choice(&mut draft, Choice::TagToggle("новый".into()), today).unwrap_err(),
            "Можно не больше 10 тегов."
        );
    }

    #[test]
    fn interval_must_be_between_one_and_365() {
        let today = date(2026, 10, 30);
        let mut draft = ItemDraft {
            recurrence: Some(RecurrenceDraft::new(RecurrenceFreq::Daily, 1)),
            ..ItemDraft::default()
        };

        for bad in ["0", "366", "abc", "-1"] {
            assert_eq!(
                apply_text(Step::Interval, &mut draft, bad, today, noon()).unwrap_err(),
                "Интервал — число от 1 до 365."
            );
        }
        apply_text(Step::Interval, &mut draft, "14", today, noon()).expect("ok");
        assert_eq!(
            draft.recurrence.as_ref().map(|rule| rule.interval),
            Some(14)
        );
    }

    #[test]
    fn last_weekday_cannot_be_removed() {
        let today = date(2026, 10, 30);
        let mut draft = ItemDraft {
            recurrence: Some(RecurrenceDraft::new(RecurrenceFreq::Weekly, 5)),
            ..ItemDraft::default()
        };

        assert!(apply_choice(&mut draft, Choice::Weekday(5), today).is_err());
        apply_choice(&mut draft, Choice::Weekday(1), today).expect("add");
        apply_choice(&mut draft, Choice::Weekday(5), today).expect("remove");
        assert_eq!(
            draft.recurrence.as_ref().map(|rule| rule.weekdays.clone()),
            Some(vec![1])
        );
    }

    #[test]
    fn category_choice_sets_value_and_explicit_null() {
        let today = date(2026, 10, 30);
        let category_id = uuid::Uuid::now_v7();
        let mut draft = ItemDraft::default();
        assert_eq!(draft.category_id, crate::domain::models::Field::Missing);

        apply_choice(&mut draft, Choice::Category(Some(category_id)), today).expect("set category");
        assert_eq!(
            draft.category_id,
            crate::domain::models::Field::Value(category_id)
        );

        apply_choice(&mut draft, Choice::Category(None), today).expect("clear category");
        assert_eq!(draft.category_id, crate::domain::models::Field::Null);
    }

    #[test]
    fn reminder_choices_enforce_mute_clear_and_three_offset_limit() {
        let today = date(2026, 10, 30);
        let remind_at = chrono::DateTime::parse_from_rfc3339("2026-11-01T10:00:00Z")
            .expect("dt")
            .with_timezone(&Utc);
        let mut draft = ItemDraft {
            remind_at: Some(remind_at),
            ..ItemDraft::default()
        };

        apply_choice(
            &mut draft,
            Choice::ReminderMode(ItemReminderMode::Custom),
            today,
        )
        .expect("custom");
        assert_eq!(draft.reminder_mode, ItemReminderMode::Custom);
        assert_eq!(draft.remind_at, Some(remind_at));

        apply_choice(&mut draft, Choice::ReminderOffsetToggle(15), today).expect("15");
        apply_choice(&mut draft, Choice::ReminderOffsetToggle(1440), today).expect("1440");
        apply_choice(&mut draft, Choice::ReminderOffsetToggle(60), today).expect("60");
        assert_eq!(draft.reminder_offsets, vec![1440, 60, 15]);

        let err = apply_choice(&mut draft, Choice::ReminderOffsetToggle(30), today).unwrap_err();
        assert_eq!(err, "Сначала уберите одно из трёх смещений.");

        apply_choice(&mut draft, Choice::ReminderOffsetToggle(60), today).expect("untoggle 60");
        assert_eq!(draft.reminder_offsets, vec![1440, 15]);

        apply_choice(&mut draft, Choice::RemindAtClear, today).expect("clear remind_at");
        assert_eq!(draft.remind_at, None);

        draft.remind_at = Some(remind_at);
        apply_choice(
            &mut draft,
            Choice::ReminderMode(ItemReminderMode::Mute),
            today,
        )
        .expect("mute");
        assert_eq!(draft.reminder_mode, ItemReminderMode::Mute);
        assert!(draft.reminder_offsets.is_empty());
        assert_eq!(draft.remind_at, None);
    }

    #[test]
    fn reminder_offset_toggle_requires_custom_mode() {
        let today = date(2026, 10, 30);
        for mode in [ItemReminderMode::Default, ItemReminderMode::Mute] {
            let mut draft = ItemDraft {
                reminder_mode: mode,
                ..ItemDraft::default()
            };
            let err = apply_choice(&mut draft, Choice::ReminderOffsetToggle(15), today)
                .expect_err("toggle outside Custom must fail");
            assert_eq!(err, "Сначала выберите режим «Свои пороги».");
            assert!(draft.reminder_offsets.is_empty());
        }
    }

    #[test]
    fn remind_at_text_parses_date_with_and_without_time_and_rejects_past_or_invalid() {
        let tz = chrono_tz::Europe::Moscow;
        // 2026-10-30 12:00 MSK = 09:00 UTC
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-30T09:00:00Z")
            .expect("now")
            .with_timezone(&Utc);
        let all_day = NaiveTime::from_hms_opt(8, 30, 0).expect("08:30");
        let mut draft = ItemDraft::default();

        // Date + time
        apply_remind_at_text(&mut draft, "завтра 15:00", all_day, tz, now).expect("tomorrow 15:00");
        assert_eq!(
            draft.remind_at,
            Some(
                chrono::DateTime::parse_from_rfc3339("2026-10-31T12:00:00Z")
                    .expect("dt")
                    .with_timezone(&Utc)
            )
        );

        // Date without time -> uses user's all_day_time (08:30 MSK = 05:30 UTC)
        apply_remind_at_text(&mut draft, "завтра", all_day, tz, now).expect("tomorrow all_day");
        assert_eq!(
            draft.remind_at,
            Some(
                chrono::DateTime::parse_from_rfc3339("2026-10-31T05:30:00Z")
                    .expect("dt")
                    .with_timezone(&Utc)
            )
        );

        // Past or equal to now -> rejected without overwriting draft.remind_at
        let saved = draft.remind_at;
        for past in ["29.10", "сегодня 09:00", "сегодня 12:00"] {
            let err = apply_remind_at_text(&mut draft, past, all_day, tz, now).unwrap_err();
            assert_eq!(err, "Время напоминания должно быть в будущем.", "{past}");
            assert_eq!(draft.remind_at, saved);
        }

        // Garbage input -> rejected with hint
        let err = apply_remind_at_text(&mut draft, "когда-нибудь", all_day, tz, now).unwrap_err();
        assert!(err.starts_with("Не понял дату и время."), "{err}");
        assert_eq!(draft.remind_at, saved);
    }
}
