//! Русская локализация: склонения, даты и разбор пользовательского ввода.

use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, Utc};
use chrono_tz::Tz;

use crate::domain::bulk::{BulkDuePreset, BulkOperation};
use crate::domain::models::ListKind;
use crate::domain::search::{BuiltInPreset, DuePreset, SavedViewScope, SearchSort, StatusQuery};
use crate::storage::repositories::saved_views::StaleViewRefs;

/// Выбрать форму существительного для числа: «1 задача», «2 задачи», «5 задач».
pub fn plural<'a>(n: i64, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let n = n.unsigned_abs();
    let last_two = n % 100;
    let last = n % 10;
    if (11..=14).contains(&last_two) {
        many
    } else if last == 1 {
        one
    } else if (2..=4).contains(&last) {
        few
    } else {
        many
    }
}

/// «5 задач».
pub fn tasks(n: i64) -> String {
    format!("{n} {}", plural(n, "задача", "задачи", "задач"))
}

/// «5 событий».
pub fn events(n: i64) -> String {
    format!("{n} {}", plural(n, "событие", "события", "событий"))
}

/// «5 покупок».
pub fn purchases(n: i64) -> String {
    format!("{n} {}", plural(n, "покупка", "покупки", "покупок"))
}

/// «5 позиций».
pub fn positions(n: i64) -> String {
    format!("{n} {}", plural(n, "позиция", "позиции", "позиций"))
}

/// «5 пунктов» черновика.
pub fn points(n: i64) -> String {
    format!("{n} {}", plural(n, "пункт", "пункта", "пунктов"))
}

/// «5 просроченных».
pub fn overdue(n: i64) -> String {
    format!(
        "{n} {}",
        plural(n, "просрочена", "просрочены", "просрочено")
    )
}

/// «5 минут».
pub fn minutes(n: i64) -> String {
    format!("{n} {}", plural(n, "минута", "минуты", "минут"))
}

/// «3 дня».
pub fn days(n: i64) -> String {
    format!("{n} {}", plural(n, "день", "дня", "дней"))
}

/// «2 часа».
pub fn hours(n: i64) -> String {
    format!("{n} {}", plural(n, "час", "часа", "часов"))
}

/// Компактная подпись смещения напоминания: «15 мин», «1 ч», «1 ч 30 мин», «3 дн», «7 дн».
pub fn lead_time_label(minutes: u16) -> String {
    const DAY: u16 = 1440;
    const HOUR: u16 = 60;
    if minutes >= DAY {
        let days = minutes / DAY;
        let rem = minutes % DAY;
        let hours = rem / HOUR;
        let mins = rem % HOUR;
        match (hours, mins) {
            (0, 0) => format!("{days} дн"),
            (h, 0) => format!("{days} дн {h} ч"),
            (0, m) => format!("{days} дн {m} мин"),
            (h, m) => format!("{days} дн {h} ч {m} мин"),
        }
    } else if minutes >= HOUR {
        let hours = minutes / HOUR;
        let mins = minutes % HOUR;
        if mins == 0 {
            format!("{hours} ч")
        } else {
            format!("{hours} ч {mins} мин")
        }
    } else {
        format!("{minutes} мин")
    }
}

/// «5 результатов».
pub fn results(n: i64) -> String {
    format!(
        "{n} {}",
        plural(n, "результат", "результата", "результатов")
    )
}

/// «5 элементов».
pub fn elements(n: i64) -> String {
    format!("{n} {}", plural(n, "элемент", "элемента", "элементов"))
}

/// Сокращённое название месяца в родительном падеже.
pub fn month_short(month: u32) -> &'static str {
    [
        "янв", "фев", "мар", "апр", "мая", "июн", "июл", "авг", "сен", "окт", "ноя", "дек",
    ]
    .get(usize::try_from(month).unwrap_or(1).saturating_sub(1))
    .copied()
    .unwrap_or("")
}

/// Сокращённое название дня недели (ISO 1..=7).
pub fn weekday_short(iso: u32) -> &'static str {
    ["пн", "вт", "ср", "чт", "пт", "сб", "вс"]
        .get(usize::try_from(iso).unwrap_or(1).saturating_sub(1))
        .copied()
        .unwrap_or("")
}

/// Полное название дня недели с заглавной буквы (ISO 1..=7).
pub fn weekday_long(iso: u32) -> &'static str {
    [
        "Понедельник",
        "Вторник",
        "Среда",
        "Четверг",
        "Пятница",
        "Суббота",
        "Воскресенье",
    ]
    .get(usize::try_from(iso).unwrap_or(1).saturating_sub(1))
    .copied()
    .unwrap_or("")
}

/// Заголовок дня: «Вторник, 4 ноя».
pub fn day_label(date: NaiveDate) -> String {
    format!(
        "{}, {} {}",
        weekday_long(date.weekday().number_from_monday()),
        date.day(),
        month_short(date.month())
    )
}

/// Заголовок группы журнала: «Вторник, 4 ноя»; будущий день — с «(впереди)».
pub fn planned_day_label(date: NaiveDate, today: NaiveDate) -> String {
    let label = day_label(date);
    if date > today {
        format!("{label} (впереди)")
    } else {
        label
    }
}

/// Подпись срока без времени.
pub const ALL_DAY: &str = "весь день";

/// Дата в человекочитаемом виде относительно `today`.
pub fn date_label(date: NaiveDate, today: NaiveDate) -> String {
    match (date - today).num_days() {
        -1 => "вчера".to_owned(),
        0 => "сегодня".to_owned(),
        1 => "завтра".to_owned(),
        2 => "послезавтра".to_owned(),
        _ if date.year() == today.year() => format!(
            "{}, {} {}",
            weekday_short(date.weekday().number_from_monday()),
            date.day(),
            month_short(date.month())
        ),
        _ => format!(
            "{} {} {}",
            date.day(),
            month_short(date.month()),
            date.year()
        ),
    }
}

/// Срок элемента: «сегодня», «завтра, 18:00», «3 ноя 2026, 18:00».
pub fn due_label(
    due_at: Option<DateTime<Utc>>,
    due_date: Option<NaiveDate>,
    timezone: Tz,
    now: DateTime<Utc>,
) -> Option<String> {
    let today = now.with_timezone(&timezone).date_naive();
    if let Some(due_at) = due_at {
        let local = due_at.with_timezone(&timezone);
        return Some(format!(
            "{}, {}",
            date_label(local.date_naive(), today),
            local.format("%H:%M")
        ));
    }
    due_date.map(|date| date_label(date, today))
}

/// Дата без относительных слов: «вт, 4 ноя», а в другом году — «5 янв 2027».
pub fn fixed_date_label(date: NaiveDate, today: NaiveDate) -> String {
    if date.year() == today.year() {
        format!(
            "{}, {} {}",
            weekday_short(date.weekday().number_from_monday()),
            date.day(),
            month_short(date.month())
        )
    } else {
        format!(
            "{} {} {}",
            date.day(),
            month_short(date.month()),
            date.year()
        )
    }
}

/// Интервал события: «ср, 11 ноя 14:00–15:30»; многодневное событие —
/// «ср, 11 ноя 14:00 — пт, 13 ноя 10:00», вседневное — «ср, 11 ноя, весь день»
/// или диапазон дат. `None` — у события нет начала.
///
/// Даты берутся из того же [`date_label`], что и срок в карточке события:
/// «завтра» рядом, «ср, 11 ноя» — дальше.
pub fn event_interval(
    start_at: Option<DateTime<Utc>>,
    start_date: Option<NaiveDate>,
    end_at: Option<DateTime<Utc>>,
    end_date: Option<NaiveDate>,
    timezone: Tz,
    now: DateTime<Utc>,
) -> Option<String> {
    let today = now.with_timezone(&timezone).date_naive();
    match (start_at, start_date) {
        (Some(start_at), _) => {
            let start = start_at.with_timezone(&timezone);
            let start_day = start.date_naive();
            let date = date_label(start_day, today);
            let Some(end_at) = end_at else {
                return Some(format!("{date}, {}", start.format("%H:%M")));
            };
            let end = end_at.with_timezone(&timezone);
            if end.date_naive() == start_day {
                Some(format!(
                    "{date} {}–{}",
                    start.format("%H:%M"),
                    end.format("%H:%M")
                ))
            } else {
                Some(format!(
                    "{date} {} — {} {}",
                    start.format("%H:%M"),
                    date_label(end.date_naive(), today),
                    end.format("%H:%M")
                ))
            }
        }
        (None, Some(start_date)) => {
            let date = date_label(start_date, today);
            match end_date.filter(|end| *end > start_date) {
                Some(end_date) => Some(format!("{date} — {}", date_label(end_date, today))),
                None => Some(format!("{date}, {ALL_DAY}")),
            }
        }
        (None, None) => None,
    }
}

/// Отклонение факта выполнения от плана: «+2 дня», «+3 ч», «раньше».
///
/// Срок без времени сравнивается по местным датам: тот же день — без пометки.
/// Срок со временем: раньше в тот же день или опоздание меньше часа — без
/// пометки, от часа до суток — целые часы вниз, от суток — целые дни вниз.
/// `None` — выполнение в срок или в тот же день раньше срока.
///
/// Число и единица разделены неразрывным пробелом: иначе клиент переносит
/// «+2» и «дня» на разные строки свёрнутой цитаты.
pub fn completion_deviation(
    due_at: Option<DateTime<Utc>>,
    due_date: Option<NaiveDate>,
    completed_at: DateTime<Utc>,
    timezone: Tz,
) -> Option<String> {
    if let Some(due_at) = due_at {
        let planned = due_at.with_timezone(&timezone);
        let actual = completed_at.with_timezone(&timezone);
        if completed_at < due_at {
            return (actual.date_naive() < planned.date_naive()).then(|| "раньше".to_owned());
        }
        let late = completed_at - due_at;
        if late < chrono::Duration::hours(1) {
            return None;
        }
        if late < chrono::Duration::days(1) {
            return Some(format!("+{}{NBSP}ч", late.num_hours()));
        }
        return Some(late_days(late.num_days()));
    }

    let planned = due_date?;
    let actual = completed_at.with_timezone(&timezone).date_naive();
    match (actual - planned).num_days() {
        late if late > 0 => Some(late_days(late)),
        late if late < 0 => Some("раньше".to_owned()),
        _ => None,
    }
}

/// Неразрывный пробел между числом и единицей в отклонении.
const NBSP: char = '\u{a0}';

/// «+2 дня» с неразрывным пробелом.
fn late_days(n: i64) -> String {
    format!("+{n}{NBSP}{}", plural(n, "день", "дня", "дней"))
}

/// Счётчик выполненных сегодня в шапке списка задач.
pub fn done_today_counter(count: usize) -> String {
    format!("✅ {count}")
}

/// С заглавной буквы.
pub fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Заголовок первого контакта: у пространства уже есть владелец.
pub const PRIVATE_SPACE_TITLE: &str = "Это частное пространство";
/// Заголовок первого контакта: пространство без владельца или не настроено.
pub const NOT_CONFIGURED_TITLE: &str = "Пространство ещё не настроено";
/// Заголовок первого контакта: в `single` больше одного household.
pub const NEEDS_ADMIN_TITLE: &str = "Нужен администратор";
/// Экран первого контакта: у пространства уже есть владелец.
pub const ASK_INVITE: &str = "Попросите приглашение у владельца.";
/// Экран первого контакта: пространство без владельца.
pub const ADMIN_COMMAND_INTRO: &str = "Владельца назначает администратор командой:";
/// Экран первого контакта: инсталляция ещё не настроена.
pub const NOT_CONFIGURED: &str = "Обратитесь к администратору.";
/// Экран первого контакта: бот не назначает владельца сам.
pub const OWNER_NOT_ASSIGNED: &str = "Бот не назначает владельца сам.";
/// Экран первого контакта: учётка администратора создана, можно попросить
/// ссылку-claim вместо CLI-команды.
pub const ADMIN_LINK_HINT: &str = "Или попросите у администратора ссылку для назначения владельца.";
/// Экран первого контакта: в `single` больше одного household.
pub const NEEDS_ADMIN: &str = "Инсталляция требует вмешательства администратора.";
/// Нейтральное сообщение, когда обновление так и не удалось обработать.
///
/// Без деталей ошибки и пользовательского текста: сообщение уходит после
/// исчерпания повторов, когда причина уже неизвестна.
pub const INTERNAL_ERROR: &str = "Не получилось выполнить действие. Попробуйте ещё раз чуть позже.";

/// Кнопка выполнения задачи.
pub const DONE_BUTTON: &str = "✓ Выполнено";
/// Кнопка отметки покупки.
pub const BOUGHT_BUTTON: &str = "✓ Куплено";
/// Кнопка группового выполнения.
pub const DONE_ALL_BUTTON: &str = "✓ Выполнить все";
/// Кнопка уборки уведомления из чата.
pub const DISMISS_BUTTON: &str = "🗑 Убрать";
/// Кнопка закрытия выбора нескольких значений.
pub const APPLY_BUTTON: &str = "Применить";
/// Всплывающее сообщение после выполнения.
pub const DONE_TOAST: &str = "Выполнено";
/// Кнопка возврата на предыдущий экран.
pub const BACK_BUTTON: &str = "⬅️ Назад";
/// Кнопка возврата в главное меню.
pub const MENU_BUTTON: &str = "🏠 Меню";
/// Кнопка сводки по запросу на постоянной клавиатуре под полем ввода.
pub const DIGEST_KEYBOARD_BUTTON: &str = "☀️ Сводка";
/// Текст носителя постоянной reply-клавиатуры: подсказывает написать задачу
/// и вызвать меню кнопкой под полем ввода.
pub const KEYBOARD_CARRIER_TEXT: &str =
    "✍️ Напишите, что нужно сделать — добавлю. Меню — кнопкой внизу 👇";
/// Подсказка свободного текста в меню при включённом разборе.
pub const MENU_HINT: &str = "Напишите задачу или покупку — я разберу.";
/// Подсказка свободного текста в меню без разбора: текст сразу становится
/// названием задачи.
pub const MENU_HINT_NO_LLM: &str = "Напишите название задачи — открою редактор задачи.";
/// Подсказка свободного текста на экране поиска и результатов.
pub const SEARCH_HINT: &str = "Напишите запрос";
/// Подсказка свободного текста на шаге ввода запроса в конструкторе фильтров.
pub const FILTER_QUERY_HINT: &str = "Напишите запрос";
/// Подсказка свободного текста на шаге ввода названия сохранённого вида.
pub const FILTER_SAVE_NAME_HINT: &str = "Напишите название вида";
/// Баннер, когда конструктор фильтров открыт, но шаг не ждёт текста.
pub const FILTER_BLOCKED_BANNER: &str = "Сначала примените или отмените фильтр";
/// Баннер, когда открыт режим массового выбора и отправлен свободный текст.
pub const BULK_BLOCKED_BANNER: &str = "Сначала завершите или отмените выбор";
/// Баннер, когда открыт экран настройки порядка отделов и отправлен текст.
pub const SHOPPING_BLOCKED_BANNER: &str = "Сначала завершите или отмените настройку";
/// Кнопка раздела «Магазины и отделы» в настройках.
pub const SHOPPING_MANAGE_BUTTON: &str = "🛒 Магазины и отделы";
/// Подпись режима сортировки покупок по отделам.
pub const SHOPPING_MODE_CATEGORY: &str = "🗂 По отделам";
/// Подпись режима сортировки покупок в обычном порядке.
pub const SHOPPING_MODE_DEFAULT: &str = "↕ По порядку";
/// Название раздела покупок без назначенного отдела.
pub const SHOPPING_NO_CATEGORY: &str = "Без категории";
/// Кнопка снятия категории с покупки.
pub const SHOPPING_CLEAR_CATEGORY_BUTTON: &str = "✖ Без категории";
/// Подсказка формы создания/переименования отдела.
pub const SHOPPING_CATEGORY_NAME_PROMPT: &str = "Напишите название отдела";
/// Подсказка формы создания/переименования магазина.
pub const SHOPPING_STORE_NAME_PROMPT: &str = "Напишите название магазина";
/// Кнопка входа в режим массового выбора.
pub const BULK_SELECT_BUTTON: &str = "☑️ Выбрать";
/// Кнопка выбора/снятия выбора со всех элементов текущей страницы.
pub const BULK_SELECT_PAGE_BUTTON: &str = "☑️ Страницу";
/// Кнопка сброса выбора в режиме массовых операций.
pub const BULK_CLEAR_BUTTON: &str = "✖ Сброс";
/// Кнопка массового переноса срока.
pub const BULK_DUE_BUTTON: &str = "📅 Срок";
/// Кнопка массового переноса в другой список.
pub const BULK_MOVE_LIST_BUTTON: &str = "📋 В список";
/// Кнопка массового назначения исполнителя.
pub const BULK_ASSIGN_BUTTON: &str = "👤 Назначить";
/// Кнопка массового удаления.
pub const BULK_DELETE_BUTTON: &str = "🗑 Удалить";
/// Кнопка отмены массовой операции в баннере.
pub const BULK_UNDO_BUTTON: &str = "↩️ Отменить";
/// Пресет срока: сегодня.
pub const BULK_DUE_TODAY_BUTTON: &str = "Сегодня";
/// Пресет срока: завтра.
pub const BULK_DUE_TOMORROW_BUTTON: &str = "Завтра";
/// Пресет срока: +1 неделя.
pub const BULK_DUE_NEXT_WEEK_BUTTON: &str = "+1 неделя";
/// Пресет срока: без срока.
pub const BULK_DUE_CLEAR_BUTTON: &str = "Без срока";

/// Подпись кнопки пресета срока в массовом переносе.
pub const fn bulk_due_preset_label(preset: BulkDuePreset) -> &'static str {
    match preset {
        BulkDuePreset::Today => BULK_DUE_TODAY_BUTTON,
        BulkDuePreset::Tomorrow => BULK_DUE_TOMORROW_BUTTON,
        BulkDuePreset::NextWeek => BULK_DUE_NEXT_WEEK_BUTTON,
        BulkDuePreset::Clear => BULK_DUE_CLEAR_BUTTON,
    }
}

/// Подпись кнопки «☑️ Все (N)» в режиме массового выбора.
pub fn bulk_select_all_button(total: i64) -> String {
    format!("☑️ Все ({total})")
}

/// Заголовок режима массового выбора: «Выбор · Выбрано: K из N».
pub fn bulk_heading(selected: usize, total: i64) -> String {
    format!("Выбор · Выбрано: {selected} из {total}")
}

/// Итоговый баннер применения массовой операции.
pub fn bulk_applied_banner(op: &BulkOperation, applied: usize, skipped: usize) -> String {
    let verb = match op {
        BulkOperation::Reschedule(_) => "Перенесено",
        BulkOperation::MoveList { .. } => "Перемещено",
        BulkOperation::Assign {
            assignee_user_id: Some(_),
        } => "Назначено",
        BulkOperation::Assign {
            assignee_user_id: None,
        } => "Снято назначение",
        BulkOperation::Complete => "Выполнено",
        BulkOperation::Delete => "Удалено",
    };
    if skipped > 0 {
        format!("{verb}: {applied} · пропущено: {skipped}")
    } else {
        format!("{verb}: {applied}")
    }
}

/// Итоговый баннер отмены массовой операции.
pub fn bulk_undone_banner(undone: usize, skipped: usize) -> String {
    if skipped > 0 {
        format!("Отменено: {undone} · пропущено: {skipped}")
    } else {
        format!("Отменено: {undone}")
    }
}
/// Баннер, когда редактор открыт, но ни одно поле не ждёт текста.
pub const EDITOR_DIRTY: &str = "Сначала сохраните или отмените правку.";

/// Подпись кнопки встроенного пресета на экране «📌 Виды».
pub const fn preset_button_label(preset: BuiltInPreset) -> &'static str {
    match preset {
        BuiltInPreset::Overdue => "⏰ Просроченные",
        BuiltInPreset::UrgentHigh => "🔴 Срочные и важные",
        BuiltInPreset::Unassigned => "👥 Общие",
        BuiltInPreset::NoDue => "📅 Без срока",
    }
}

/// Короткое название встроенного пресета для хлебных крошек.
pub const fn preset_short_name(preset: BuiltInPreset) -> &'static str {
    match preset {
        BuiltInPreset::Overdue => "Просроченные",
        BuiltInPreset::UrgentHigh => "Срочные и важные",
        BuiltInPreset::Unassigned => "Общие",
        BuiltInPreset::NoDue => "Без срока",
    }
}

/// Подпись фильтра статуса.
pub const fn status_query_label(status: StatusQuery) -> &'static str {
    match status {
        StatusQuery::Open => "Открытые",
        StatusQuery::Done => "Выполненные",
        StatusQuery::All => "Все",
    }
}

/// Подпись типа списка в фильтре.
pub const fn list_kind_label(kind: ListKind) -> &'static str {
    match kind {
        ListKind::Tasks => "Задачи",
        ListKind::Shopping => "Покупки",
        ListKind::Checklist => "Чек-листы",
        ListKind::Events => "События",
    }
}

/// Подпись пресета срока в фильтре.
pub const fn due_preset_label(preset: DuePreset) -> &'static str {
    match preset {
        DuePreset::Overdue => "Просроченные",
        DuePreset::Today => "На сегодня",
        DuePreset::Tomorrow => "На завтра",
        DuePreset::Next7Days => "На 7 дней",
        DuePreset::NoDue => "Без срока",
        DuePreset::HasDue => "Со сроком",
    }
}

/// Подпись режима сортировки.
pub const fn search_sort_label(sort: SearchSort) -> &'static str {
    match sort {
        SearchSort::Default => "По умолчанию",
        SearchSort::DueAsc => "По сроку",
        SearchSort::PriorityDesc => "По приоритету",
        SearchSort::CreatedDesc => "Сначала новые",
        SearchSort::UpdatedDesc => "По обновлению",
    }
}

/// Подпись области видимости сохранённого вида.
pub const fn saved_view_scope_label(scope: SavedViewScope) -> &'static str {
    match scope {
        SavedViewScope::Household => "Семейный",
        SavedViewScope::Personal => "Личный",
    }
}

/// Пояснение о неактуальных ссылках в сохранённом виде.
pub const fn stale_view_refs_notice(refs: StaleViewRefs) -> Option<&'static str> {
    match (refs.list_unavailable, refs.assignee_unavailable) {
        (false, false) => None,
        (true, true) => Some(
            "⚠️ Фильтр ссылается на архивированный или удалённый список и на участника, \
             которого больше нет в пространстве — выдача может быть пустой.",
        ),
        (true, false) => Some(
            "⚠️ Фильтр ссылается на архивированный или удалённый список — выдача может быть пустой.",
        ),
        (false, true) => Some(
            "⚠️ Фильтр ссылается на участника, которого больше нет в пространстве — выдача может быть пустой.",
        ),
    }
}
/// Подсказка свободного текста в списке: текст добавит позиции в этот список.
pub fn list_hint(name: &str) -> String {
    format!("Напишите — добавлю в «{name}»")
}
/// Подсказка свободного текста на экране покупок без разбора: текст делится
/// на позиции по запятым и переводам строк.
pub fn split_list_hint(name: &str) -> String {
    format!("Напишите — добавлю в «{name}» (через запятую или с новой строки)")
}
/// Раздел выполненных сегодня задач в списке.
pub const DONE_TODAY_TITLE: &str = "Выполнено сегодня";
/// Кнопка включения режима правки списка покупок.
pub const EDIT_BUTTON: &str = "✏️ Править";
/// Кнопка выключения режима правки списка покупок.
pub const EDIT_FINISH_BUTTON: &str = "✓ Закончить правку";
/// Пометка режима правки в заголовке списка покупок.
pub const EDIT_MODE_TITLE: &str = "правка";
/// Кнопка открытия списка из уведомления.
pub const OPEN_LIST_BUTTON: &str = "📋 Открыть список";

/// Команда CLI для назначения владельца с подставленным Telegram ID.
pub fn owner_command(telegram_id: i64) -> String {
    format!("tasklerq admin user add --telegram-id {telegram_id} --role owner")
}

/// Заголовок экрана «Интеграции».
pub const INTEGRATIONS_TITLE: &str = "Интеграции";
/// Экран «Интеграции» без активных токенов.
pub const INTEGRATIONS_EMPTY: &str = "Активных токенов нет.";
/// Кнопка выпуска токена для Home Assistant.
pub const ISSUE_HA_TOKEN_BUTTON: &str = "➕ Выпустить токен для HA";
/// Имя токена, выпускаемого в боте.
pub const HA_TOKEN_NAME: &str = "Home Assistant";
/// Предупреждение о сроке жизни сообщения с токеном.
pub const SECRET_MESSAGE_EXPIRES: &str = "Сообщение удалится через час";
/// Кнопка подтверждения, что токен сохранён.
pub const SECRET_SAVED_BUTTON: &str = "Я сохранил";
/// Ответ на кнопку «Я сохранил».
pub const SECRET_MESSAGE_DELETED: &str = "Сообщение удалено.";
/// Токен ещё не использовался.
pub const TOKEN_NEVER_USED: &str = "не использовался";
/// Пояснение на экране подтверждения отзыва токена.
pub const TOKEN_STOPS_WORKING: &str = "Интеграция, которая им пользуется, перестанет работать.";
/// Баннер после успешного отзыва токена.
pub const TOKEN_REVOKED: &str = "Токен отозван.";
/// Баннер, если токен уже был отозван раньше.
pub const TOKEN_ALREADY_REVOKED: &str = "Токен уже отозван.";

/// Строка «последнее использование» для списка токенов.
pub fn token_last_used(
    last_used_at: Option<DateTime<Utc>>,
    timezone: Tz,
    now: DateTime<Utc>,
) -> String {
    match last_used_at {
        Some(at) => {
            let local = at.with_timezone(&timezone);
            let today = now.with_timezone(&timezone).date_naive();
            format!(
                "Последнее использование: {}, {}",
                date_label(local.date_naive(), today),
                local.format("%H:%M")
            )
        }
        None => TOKEN_NEVER_USED.to_owned(),
    }
}

/// Кнопка отзыва токена в списке.
pub fn token_revoke_button(name: &str, prefix: &str) -> String {
    format!("🚫 Отозвать «{name} {prefix}»")
}

/// Заголовок подтверждения отзыва токена.
pub fn confirm_revoke_token(name: &str, prefix: &str) -> String {
    format!("Отозвать токен «{name}» ({prefix})?")
}

/// Количество с единицей: «2 л», «1,5 кг».
pub fn quantity_label(quantity: f64, unit: Option<&str>) -> String {
    let mut number = format!("{quantity:.3}");
    while number.ends_with('0') {
        number.pop();
    }
    if number.ends_with('.') {
        number.pop();
    }
    let number = number.replace('.', ",");
    match unit.map(str::trim).filter(|unit| !unit.is_empty()) {
        Some(unit) => format!("{number} {unit}"),
        None => number,
    }
}

/// Позиция списка: название и количество через точку.
pub fn position_label(title: &str, quantity: Option<f64>, unit: Option<&str>) -> String {
    let mut label = title.to_owned();
    if let Some(quantity) = quantity {
        label.push_str(&format!(" · {}", quantity_label(quantity, unit)));
    }
    label
}

/// Результат разбора срока, введённого пользователем.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedDue {
    /// Дата; пусто, если введено только время.
    pub date: Option<NaiveDate>,
    /// Время; пусто для срока «на весь день».
    pub time: Option<NaiveTime>,
}

/// Подсказка с форматом срока.
pub const DUE_HINT: &str =
    "Примеры: «завтра», «чт 12:00», «25.12», «25.12.2026», «25.12 18:30» или «18:30».";

/// Подсказка с форматом конца события.
///
/// Время без даты относится ко дню начала, а если оно не позже времени начала —
/// к следующему дню.
pub const END_HINT: &str = "Примеры: «15:30», «завтра 15:30», «25.12» или «25.12.2026». Без даты время относится к дню начала.";

/// Разобрать срок: «сегодня», «завтра», «послезавтра», `ДД.ММ[.ГГГГ]`,
/// `ЧЧ:ММ` и их сочетания. `None` — формат не распознан.
pub fn parse_due(input: &str, today: NaiveDate) -> Option<ParsedDue> {
    let lowered = input.trim().to_lowercase();
    if lowered.is_empty() {
        return None;
    }

    let mut date = None;
    let mut time = None;
    for token in lowered.split_whitespace() {
        match token {
            "сегодня" => date = Some(today),
            "завтра" => date = Some(today + chrono::Duration::days(1)),
            "послезавтра" => date = Some(today + chrono::Duration::days(2)),
            _ if token.contains(':') => time = Some(parse_time(token)?),
            _ => date = Some(parse_date(token, today)?),
        }
    }
    if date.is_none() && time.is_none() {
        return None;
    }
    Some(ParsedDue { date, time })
}

fn parse_time(token: &str) -> Option<NaiveTime> {
    let (hours, minutes) = token.split_once(':')?;
    if hours.len() > 2 || minutes.len() != 2 {
        return None;
    }
    NaiveTime::from_hms_opt(hours.parse().ok()?, minutes.parse().ok()?, 0)
}

fn parse_date(token: &str, today: NaiveDate) -> Option<NaiveDate> {
    if let Some(weekday) = weekday_from_short(token) {
        let current = today.weekday().number_from_monday();
        let delta = (weekday + 7 - current) % 7;
        return Some(today + chrono::Duration::days(i64::from(delta)));
    }
    let parts: Vec<&str> = token.split(['.', '/', '-']).collect();
    match parts.as_slice() {
        [day, month] => {
            NaiveDate::from_ymd_opt(today.year(), month.parse().ok()?, day.parse().ok()?)
        }
        [day, month, year] => {
            let mut year: i32 = year.parse().ok()?;
            if year < 100 {
                year += 2000;
            }
            NaiveDate::from_ymd_opt(year, month.parse().ok()?, day.parse().ok()?)
        }
        _ => None,
    }
}

/// ISO-номер дня недели по короткому русскому названию.
fn weekday_from_short(token: &str) -> Option<u32> {
    match token {
        "пн" => Some(1),
        "вт" => Some(2),
        "ср" => Some(3),
        "чт" => Some(4),
        "пт" => Some(5),
        "сб" => Some(6),
        "вс" => Some(7),
        _ => None,
    }
}

/// Разобрать положительное число с точкой или запятой.
pub fn parse_number(input: &str) -> Option<f64> {
    let value: f64 = input.trim().replace(',', ".").parse().ok()?;
    (value.is_finite() && value > 0.0).then_some(value)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).expect("date")
    }

    #[test]
    fn plural_forms_follow_russian_rules() {
        let forms: Vec<String> = [0, 1, 2, 4, 5, 11, 12, 14, 21, 22, 25, 101, 111]
            .iter()
            .map(|n| tasks(*n))
            .collect();
        assert_eq!(
            forms,
            [
                "0 задач",
                "1 задача",
                "2 задачи",
                "4 задачи",
                "5 задач",
                "11 задач",
                "12 задач",
                "14 задач",
                "21 задача",
                "22 задачи",
                "25 задач",
                "101 задача",
                "111 задач"
            ]
        );
        assert_eq!(purchases(1), "1 покупка");
        assert_eq!(purchases(3), "3 покупки");
        assert_eq!(purchases(7), "7 покупок");
        assert_eq!(positions(2), "2 позиции");
        assert_eq!(points(1), "1 пункт");
        assert_eq!(points(2), "2 пункта");
        assert_eq!(points(5), "5 пунктов");
        assert_eq!(points(21), "21 пункт");
    }

    #[test]
    fn events_plural_forms() {
        assert_eq!(events(1), "1 событие");
        assert_eq!(events(2), "2 события");
        assert_eq!(events(5), "5 событий");
        assert_eq!(events(11), "11 событий");
        assert_eq!(events(21), "21 событие");
        assert_eq!(events(22), "22 события");
    }

    #[test]
    fn dates_are_relative_then_absolute() {
        let today = date(2026, 10, 30);
        assert_eq!(date_label(date(2026, 10, 29), today), "вчера");
        assert_eq!(date_label(today, today), "сегодня");
        assert_eq!(date_label(date(2026, 10, 31), today), "завтра");
        assert_eq!(date_label(date(2026, 11, 1), today), "послезавтра");
        assert_eq!(date_label(date(2026, 11, 3), today), "вт, 3 ноя");
        assert_eq!(date_label(date(2027, 1, 5), today), "5 янв 2027");
    }

    #[test]
    fn event_interval_shows_one_day_multi_day_and_all_day() {
        let tz: Tz = "Europe/Moscow".parse().expect("tz");
        let now = Utc.with_ymd_and_hms(2026, 11, 10, 9, 0, 0).unwrap();
        let at = |d: u32, h: u32, m: u32| {
            tz.with_ymd_and_hms(2026, 11, d, h, m, 0)
                .unwrap()
                .with_timezone(&Utc)
        };

        assert_eq!(
            event_interval(
                Some(at(11, 14, 0)),
                None,
                Some(at(11, 15, 30)),
                None,
                tz,
                now,
            )
            .as_deref(),
            Some("завтра 14:00–15:30")
        );
        assert_eq!(
            event_interval(
                Some(at(16, 14, 0)),
                None,
                Some(at(18, 10, 0)),
                None,
                tz,
                now,
            )
            .as_deref(),
            Some("пн, 16 ноя 14:00 — ср, 18 ноя 10:00")
        );
        assert_eq!(
            event_interval(None, Some(date(2026, 11, 11)), None, None, tz, now).as_deref(),
            Some("завтра, весь день")
        );
        assert_eq!(
            event_interval(
                None,
                Some(date(2026, 11, 16)),
                None,
                Some(date(2026, 11, 18)),
                tz,
                now,
            )
            .as_deref(),
            Some("пн, 16 ноя — ср, 18 ноя")
        );
        assert_eq!(
            event_interval(None, None, None, None, tz, now),
            None,
            "an event without a start has no interval"
        );
    }

    #[test]
    fn due_label_uses_local_time() {
        let tz: Tz = "Europe/Moscow".parse().expect("tz");
        let now = Utc.with_ymd_and_hms(2026, 10, 30, 9, 0, 0).unwrap();
        let due = Utc.with_ymd_and_hms(2026, 10, 31, 15, 0, 0).unwrap();

        assert_eq!(
            due_label(Some(due), None, tz, now).as_deref(),
            Some("завтра, 18:00")
        );
        assert_eq!(
            due_label(None, Some(date(2026, 10, 30)), tz, now).as_deref(),
            Some("сегодня")
        );
        assert_eq!(due_label(None, None, tz, now), None);
    }

    #[test]
    fn due_input_accepts_documented_formats() {
        let today = date(2026, 10, 30);
        let time = NaiveTime::from_hms_opt(18, 30, 0);

        assert_eq!(
            parse_due("завтра", today),
            Some(ParsedDue {
                date: Some(date(2026, 10, 31)),
                time: None
            })
        );
        assert_eq!(
            parse_due("25.12", today),
            Some(ParsedDue {
                date: Some(date(2026, 12, 25)),
                time: None
            })
        );
        assert_eq!(
            parse_due("25.12.2027 18:30", today),
            Some(ParsedDue {
                date: Some(date(2027, 12, 25)),
                time
            })
        );
        assert_eq!(
            parse_due("18:30", today),
            Some(ParsedDue { date: None, time })
        );
        assert_eq!(
            parse_due("чт 12:00", today),
            Some(ParsedDue {
                date: Some(date(2026, 11, 5)),
                time: NaiveTime::from_hms_opt(12, 0, 0),
            }),
            "a short weekday picks the next such day, including today"
        );
        assert_eq!(parse_due("32.13", today), None);
        assert_eq!(parse_due("когда-нибудь", today), None);
        assert_eq!(parse_due("25:99", today), None);
        assert_eq!(parse_due("", today), None);
    }

    #[test]
    fn fixed_dates_have_no_relative_words() {
        let today = date(2025, 11, 6);
        assert_eq!(fixed_date_label(date(2025, 11, 4), today), "вт, 4 ноя");
        assert_eq!(fixed_date_label(today, today), "чт, 6 ноя");
        assert_eq!(fixed_date_label(date(2027, 1, 5), today), "5 янв 2027");
    }

    #[test]
    fn deviation_of_an_all_day_due_counts_local_days() {
        let tz: Tz = "Europe/Moscow".parse().expect("tz");
        let completed = Utc.with_ymd_and_hms(2026, 11, 6, 10, 47, 0).unwrap();

        // Срок 4 ноября, факт 6 ноября: местная дата позже на два дня.
        assert_eq!(
            completion_deviation(None, Some(date(2026, 11, 4)), completed, tz).as_deref(),
            Some("+2\u{a0}дня")
        );
        assert_eq!(
            completion_deviation(None, Some(date(2026, 11, 5)), completed, tz).as_deref(),
            Some("+1\u{a0}день")
        );
        assert_eq!(
            completion_deviation(None, Some(date(2026, 11, 1)), completed, tz).as_deref(),
            Some("+5\u{a0}дней")
        );
        assert_eq!(
            completion_deviation(None, Some(date(2026, 10, 27)), completed, tz).as_deref(),
            Some("+10\u{a0}дней")
        );
        assert_eq!(
            completion_deviation(None, Some(date(2026, 10, 16)), completed, tz).as_deref(),
            Some("+21\u{a0}день")
        );
        assert_eq!(
            completion_deviation(None, Some(date(2026, 11, 6)), completed, tz),
            None,
            "the same local day is on time"
        );
        assert_eq!(
            completion_deviation(None, Some(date(2026, 11, 7)), completed, tz).as_deref(),
            Some("раньше")
        );
        assert_eq!(completion_deviation(None, None, completed, tz), None);
    }

    #[test]
    fn deviation_of_a_timed_due_uses_hours_then_days() {
        let tz: Tz = "Europe/Moscow".parse().expect("tz");
        // Плановый срок: 6 ноября 13:47 по Москве.
        let due = Utc.with_ymd_and_hms(2026, 11, 6, 10, 47, 0).unwrap();
        let at = |day: u32, hour: u32, minute: u32| {
            Utc.with_ymd_and_hms(2026, 11, day, hour, minute, 0)
                .unwrap()
        };

        assert_eq!(
            completion_deviation(Some(due), None, at(4, 10, 47), tz).as_deref(),
            Some("раньше"),
            "a whole day earlier"
        );
        assert_eq!(
            completion_deviation(Some(due), None, at(6, 9, 0), tz),
            None,
            "earlier on the same day is not marked"
        );
        assert_eq!(
            completion_deviation(Some(due), None, at(6, 10, 46), tz),
            None,
            "less than an hour late is not marked"
        );
        assert_eq!(
            completion_deviation(Some(due), None, at(6, 11, 47), tz).as_deref(),
            Some("+1\u{a0}ч"),
            "exactly one hour late"
        );
        assert_eq!(
            completion_deviation(Some(due), None, at(7, 10, 46), tz).as_deref(),
            Some("+23\u{a0}ч"),
            "23 hours 59 minutes late"
        );
        assert_eq!(
            completion_deviation(Some(due), None, at(7, 10, 47), tz).as_deref(),
            Some("+1\u{a0}день"),
            "exactly 24 hours late"
        );
        assert_eq!(
            completion_deviation(Some(due), None, at(8, 10, 47), tz).as_deref(),
            Some("+2\u{a0}дня")
        );
        assert_eq!(
            completion_deviation(Some(due), None, at(10, 10, 47), tz).as_deref(),
            Some("+4\u{a0}дня")
        );
        assert_eq!(
            completion_deviation(Some(due), None, at(21, 10, 47), tz).as_deref(),
            Some("+15\u{a0}дней")
        );
    }

    #[test]
    fn quantities_use_decimal_comma() {
        assert_eq!(quantity_label(2.0, Some("л")), "2 л");
        assert_eq!(quantity_label(1.5, Some("кг")), "1,5 кг");
        assert_eq!(quantity_label(10.0, None), "10");
        assert_eq!(parse_number("1,5"), Some(1.5));
        assert_eq!(parse_number("0"), None);
        assert_eq!(parse_number("abc"), None);
    }

    #[test]
    fn bulk_plurals_and_banners_follow_rules_and_avoid_forbidden_word() {
        let forms: Vec<String> = [0, 1, 2, 4, 5, 11, 12, 14, 21, 22, 25, 101, 111]
            .iter()
            .map(|n| elements(*n))
            .collect();
        assert_eq!(
            forms,
            [
                "0 элементов",
                "1 элемент",
                "2 элемента",
                "4 элемента",
                "5 элементов",
                "11 элементов",
                "12 элементов",
                "14 элементов",
                "21 элемент",
                "22 элемента",
                "25 элементов",
                "101 элемент",
                "111 элементов",
            ]
        );

        assert_eq!(bulk_select_all_button(12), "☑️ Все (12)");
        assert_eq!(bulk_heading(3, 12), "Выбор · Выбрано: 3 из 12");
        assert_eq!(bulk_due_preset_label(BulkDuePreset::Today), "Сегодня");
        assert_eq!(bulk_due_preset_label(BulkDuePreset::Tomorrow), "Завтра");
        assert_eq!(bulk_due_preset_label(BulkDuePreset::NextWeek), "+1 неделя");
        assert_eq!(bulk_due_preset_label(BulkDuePreset::Clear), "Без срока");

        let ops = [
            (
                BulkOperation::Reschedule(crate::domain::bulk::BulkReschedule::Preset(
                    BulkDuePreset::Tomorrow,
                )),
                "Перенесено: 4",
                "Перенесено: 4 · пропущено: 2",
            ),
            (
                BulkOperation::MoveList {
                    list_id: uuid::Uuid::nil(),
                },
                "Перемещено: 4",
                "Перемещено: 4 · пропущено: 2",
            ),
            (
                BulkOperation::Assign {
                    assignee_user_id: Some(uuid::Uuid::nil()),
                },
                "Назначено: 4",
                "Назначено: 4 · пропущено: 2",
            ),
            (
                BulkOperation::Assign {
                    assignee_user_id: None,
                },
                "Снято назначение: 4",
                "Снято назначение: 4 · пропущено: 2",
            ),
            (
                BulkOperation::Complete,
                "Выполнено: 4",
                "Выполнено: 4 · пропущено: 2",
            ),
            (
                BulkOperation::Delete,
                "Удалено: 4",
                "Удалено: 4 · пропущено: 2",
            ),
        ];

        let mut all_strings: Vec<String> = vec![
            BULK_SELECT_BUTTON.to_owned(),
            BULK_SELECT_PAGE_BUTTON.to_owned(),
            BULK_CLEAR_BUTTON.to_owned(),
            BULK_DUE_BUTTON.to_owned(),
            BULK_MOVE_LIST_BUTTON.to_owned(),
            BULK_ASSIGN_BUTTON.to_owned(),
            BULK_DELETE_BUTTON.to_owned(),
            BULK_UNDO_BUTTON.to_owned(),
            BULK_DUE_TODAY_BUTTON.to_owned(),
            BULK_DUE_TOMORROW_BUTTON.to_owned(),
            BULK_DUE_NEXT_WEEK_BUTTON.to_owned(),
            BULK_DUE_CLEAR_BUTTON.to_owned(),
            BULK_BLOCKED_BANNER.to_owned(),
            bulk_select_all_button(5),
            bulk_heading(2, 5),
        ];

        for (op, expected_no_skip, expected_with_skip) in ops {
            let no_skip = bulk_applied_banner(&op, 4, 0);
            let with_skip = bulk_applied_banner(&op, 4, 2);
            assert_eq!(no_skip, expected_no_skip);
            assert_eq!(with_skip, expected_with_skip);
            all_strings.push(no_skip);
            all_strings.push(with_skip);
        }

        let undo_no_skip = bulk_undone_banner(3, 0);
        let undo_with_skip = bulk_undone_banner(3, 1);
        assert_eq!(undo_no_skip, "Отменено: 3");
        assert_eq!(undo_with_skip, "Отменено: 3 · пропущено: 1");
        all_strings.push(undo_no_skip);
        all_strings.push(undo_with_skip);

        for text in all_strings {
            assert!(
                !text.to_lowercase().contains("готово"),
                "bulk UI string must not contain forbidden word: {text}"
            );
        }
    }

    #[test]
    fn lead_time_label_formats_presets_and_compound_durations() {
        assert_eq!(lead_time_label(5), "5 мин");
        assert_eq!(lead_time_label(15), "15 мин");
        assert_eq!(lead_time_label(30), "30 мин");
        assert_eq!(lead_time_label(60), "1 ч");
        assert_eq!(lead_time_label(90), "1 ч 30 мин");
        assert_eq!(lead_time_label(180), "3 ч");
        assert_eq!(lead_time_label(1440), "1 дн");
        assert_eq!(lead_time_label(1500), "1 дн 1 ч");
        assert_eq!(lead_time_label(1445), "1 дн 5 мин");
        assert_eq!(lead_time_label(1505), "1 дн 1 ч 5 мин");
        assert_eq!(lead_time_label(4320), "3 дн");
        assert_eq!(lead_time_label(10_080), "7 дн");
    }
}
