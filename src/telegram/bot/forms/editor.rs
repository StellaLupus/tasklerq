//! Единый редактор: экран полей, экран одного поля и сохранение слиянием по
//! `touched`.

use std::collections::BTreeSet;

use chrono::NaiveTime;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::models::{
    Field, Item, ItemPatch, ItemReminderMode, ListKind, MonthRule, Recurrence, RecurrenceFreq,
};
use crate::domain::recurrence::rule_changed;
use crate::domain::settings::{NotificationSettings, parse_hhmm};
use crate::domain::validation::validate_new_item;
use crate::storage::repositories::{items, lists, shopping, users};
use crate::telegram::rich::Button;
use crate::telegram::ru;

use super::state::{apply_choice, apply_remind_at_text, apply_text, today};
use super::view::{choice_buttons, prompt_hint, prompt_title, units_row};
use crate::telegram::bot::card::{
    describe_recurrence_draft, parent_crumb_name, parent_crumb_name_or_list, parent_is_list,
    priority_label, reminder_summary,
};
use crate::telegram::bot::model::{
    Action, Choice, Duplicate, Editor, EditorField, EditorTarget, Form, FormAct, ItemDraft,
    ItemSnapshot, RecurrenceDraft, Screen, Step, Ui, screen_heading_names,
};
use crate::telegram::bot::screens::{clip, page_bounds};
use crate::telegram::bot::{Ctx, Fail, into_sqlx};

impl Editor {
    /// Редактор создаёт новый элемент.
    fn is_new(&self) -> bool {
        matches!(self.target, EditorTarget::New { .. })
    }

    /// Редактор правит пункт черновика LLM.
    fn is_draft_item(&self) -> bool {
        matches!(self.target, EditorTarget::DraftItem { .. })
    }

    /// Экран «Список» переключает и тип: так создают элемент и правят пункт
    /// черновика без выбранного списка.
    fn allows_list_switch(&self) -> bool {
        self.is_new() || self.is_draft_item()
    }

    /// Идентификатор элемента и экран возврата в одном разборе цели.
    fn screen_parts(&self) -> (Option<Uuid>, Screen) {
        match &self.target {
            EditorTarget::New { back, .. } => (None, back.clone()),
            EditorTarget::Item { item_id, back, .. } => (Some(*item_id), back.clone()),
            EditorTarget::DraftItem { draft_id, .. } => (
                None,
                Screen::Draft {
                    draft_id: *draft_id,
                },
            ),
        }
    }

    /// Куда вернуться после сохранения или отмены.
    fn back(&self) -> Screen {
        self.screen_parts().1
    }

    /// Экран редактора для `telegram_views`.
    fn screen(&self) -> Screen {
        let (item_id, back) = self.screen_parts();
        Screen::Editor {
            item_id,
            back: Box::new(back),
        }
    }
}

/// Сохранить редактор и показать его экран.
pub(super) async fn show(ctx: &mut Ctx<'_>, editor: Editor) -> Result<(), Fail> {
    let screen = editor.screen();
    super::put(ctx, &Form::Editor(editor)).await?;
    Box::pin(ctx.present(screen)).await
}

/// Экран редактора из `telegram_views`: живое состояние или «устарела».
pub async fn screen(ctx: &mut Ctx<'_>, item_id: Option<Uuid>, back: &Screen) -> Result<Ui, Fail> {
    match super::load(ctx).await? {
        Some(Form::Editor(editor))
            if editor.screen()
                == (Screen::Editor {
                    item_id,
                    back: Box::new(back.clone()),
                }) =>
        {
            view(ctx, editor).await
        }
        _ => expired_view(ctx, item_id, back).await,
    }
}

async fn expired_view(ctx: &mut Ctx<'_>, item_id: Option<Uuid>, back: &Screen) -> Result<Ui, Fail> {
    let screen = Screen::Editor {
        item_id,
        back: Box::new(back.clone()),
    };
    let parent = match parent_crumb_name(ctx, back).await? {
        Some(name) => Some(name),
        None if parent_is_list(back) => expired_list_name(ctx, item_id, back).await?,
        None => None,
    };
    let label = match (item_id, back) {
        (Some(_), _) => "Открыть карточку",
        (None, Screen::Draft { .. }) => "К черновику",
        (None, Screen::Menu) => "В меню",
        (None, _) => "К списку",
    };
    let mut row = vec![crate::telegram::rich::button(
        label,
        Action::Go { to: back.clone() },
    )];
    if screen.depth() > 2 {
        row.push(crate::telegram::rich::button(
            ru::MENU_BUTTON,
            Action::Go { to: Screen::Menu },
        ));
    }
    Ok(
        screen_heading_names(&screen, "Правка устарела", parent.as_deref(), None, None)
            .text("Начнём заново?")
            .row(row),
    )
}

/// Имя списка для крошек истёкшего редактора: у правки — список элемента, у
/// создания из списка — сам список.
async fn expired_list_name(
    ctx: &mut Ctx<'_>,
    item_id: Option<Uuid>,
    back: &Screen,
) -> Result<Option<String>, Fail> {
    let household_id = ctx.household()?.id;
    let list_id = match (item_id, back) {
        (Some(item_id), _) => match items::get(&mut *ctx.conn, household_id, item_id).await {
            Ok(item) => Some(item.list_id),
            Err(DomainError::NotFound) => None,
            Err(error) => return Err(error.into()),
        },
        (None, Screen::List { list_id, .. }) => Some(*list_id),
        _ => None,
    };
    match list_id {
        Some(list_id) => match lists::get(&mut *ctx.conn, household_id, list_id).await {
            Ok(list) => Ok(Some(list.name)),
            Err(DomainError::NotFound) => Ok(None),
            Err(error) => Err(error.into()),
        },
        None => Ok(None),
    }
}

/// Экран редактора или открытого поля.
pub async fn view(ctx: &mut Ctx<'_>, editor: Editor) -> Result<Ui, Fail> {
    if editor.conflict.is_some() {
        let EditorTarget::Item { item_id, .. } = &editor.target else {
            return main_view(ctx, &editor).await;
        };
        return conflict_view(ctx, &editor, *item_id).await;
    }
    if let Some(duplicate) = &editor.duplicate {
        return Ok(duplicate_screen(&editor, duplicate));
    }
    match editor.field {
        Some(step) => Box::pin(field_view(ctx, &editor, step)).await,
        None => Box::pin(main_view(ctx, &editor)).await,
    }
}

fn duplicate_screen(editor: &Editor, duplicate: &Duplicate) -> Ui {
    let mut ui = Ui::new();
    if let Some(error) = &editor.error {
        ui = ui.bold(format!("⚠️ {error}"));
    }
    super::view::duplicate_view(ui, duplicate, &editor.draft)
}

fn button(label: impl Into<String>, act: FormAct) -> Button<Action> {
    crate::telegram::rich::button(label, Action::Form { act })
}

fn field_button(label: &str, step: Step) -> Button<Action> {
    button(label, FormAct::Go(step))
}

fn choice(label: impl Into<String>, choice: Choice) -> Button<Action> {
    button(label, FormAct::Choose(choice))
}

async fn list_of_editor(
    ctx: &mut Ctx<'_>,
    editor: &Editor,
) -> Result<crate::domain::models::List, Fail> {
    let household_id = ctx.household()?.id;
    Ok(lists::get(&mut *ctx.conn, household_id, editor.list_id).await?)
}

async fn main_view(ctx: &mut Ctx<'_>, editor: &Editor) -> Result<Ui, Fail> {
    let list = list_of_editor(ctx, editor).await?;
    let kind = list.kind;
    let is_shopping = kind == ListKind::Shopping;
    let shopping_like = !matches!(kind, ListKind::Tasks | ListKind::Events);
    let events = kind == ListKind::Events;
    let screen = editor.screen();
    let back = editor.back();
    let parent = parent_crumb_name_or_list(ctx, &back, &list.name).await?;
    let title = if editor.draft.title.trim().is_empty() {
        "(без названия)".to_owned()
    } else {
        clip(&editor.draft.title, 60)
    };
    let mut ui = screen_heading_names(&screen, &title, parent.as_deref(), None, None);
    if let Some(error) = &editor.error {
        ui = ui.bold(format!("⚠️ {error}"));
    }
    for line in values(ctx, editor, kind).await? {
        ui = ui.text(line);
    }

    if events {
        ui = ui
            .row(vec![
                field_button("📅 Начало", Step::Due),
                field_button("🏁 Конец", Step::End),
            ])
            .row(vec![
                field_button("🔁 Повторение", Step::Recurrence),
                field_button("👤 Чьё событие", Step::Assignee),
            ])
            .row(vec![
                field_button("🏷 Теги", Step::Tags),
                field_button("📝 Заметка", Step::Notes),
            ]);
        if !editor.is_draft_item() {
            ui = ui.row(vec![field_button("🔔 Напоминания", Step::Reminder)]);
        }
        ui = ui.row(vec![
            field_button("📋 Список", Step::List),
            field_button("✏️ Название", Step::Title),
        ]);
    } else if shopping_like {
        ui = ui.row(vec![
            field_button("🔢 Количество", Step::Quantity),
            field_button("📏 Единица", Step::Unit),
        ]);
        if is_shopping {
            ui = ui.row(vec![field_button("🗂 Отдел", Step::Category)]);
        }
        ui = ui
            .row(vec![
                field_button("📝 Заметка", Step::Notes),
                field_button("👤 Исполнитель", Step::Assignee),
            ])
            .row(vec![
                field_button("📋 Список", Step::List),
                field_button("✏️ Название", Step::Title),
            ]);
    } else {
        ui = ui
            .row(vec![
                field_button("📅 Срок", Step::Due),
                field_button("🔴 Приоритет", Step::Priority),
            ])
            .row(vec![
                field_button("👤 Исполнитель", Step::Assignee),
                field_button("🏷 Теги", Step::Tags),
            ])
            .row(vec![
                field_button("🧩 Подзадачи", Step::Subtasks),
                field_button("🔁 Повторение", Step::Recurrence),
            ]);
        if !editor.is_draft_item() {
            ui = ui.row(vec![field_button("🔔 Напоминания", Step::Reminder)]);
        }
        ui = ui.row(vec![
            field_button("📝 Описание", Step::Notes),
            field_button("📋 Список", Step::List),
            field_button("✏️ Название", Step::Title),
        ]);
    }

    ui = ui.row(vec![button("💾 Сохранить", FormAct::Save)]);
    let mut cancel = vec![button("✖ Отмена", FormAct::Cancel)];
    if screen.depth() > 2 {
        cancel.push(crate::telegram::rich::button(
            ru::MENU_BUTTON,
            Action::Go { to: Screen::Menu },
        ));
    }
    Ok(ui.row(cancel))
}

async fn field_view(ctx: &mut Ctx<'_>, editor: &Editor, step: Step) -> Result<Ui, Fail> {
    let list = list_of_editor(ctx, editor).await?;
    let kind = list.kind;
    let screen = editor.screen();
    let back = editor.back();
    let parent = parent_crumb_name_or_list(ctx, &back, &list.name).await?;
    let mut ui = Ui::new();
    if let Some(error) = &editor.error {
        ui = ui.bold(format!("⚠️ {error}"));
    }
    for line in values(ctx, editor, kind).await? {
        ui = ui.text(line);
    }
    ui = ui.heading(screen.trail_with_names(
        prompt_title(step, kind),
        parent.as_deref(),
        None,
        Some("Редактор"),
    ));
    if step.expects_text() && step != Step::Subtasks {
        ui = ui.text(prompt_hint(step, &editor.draft));
    }

    match step {
        Step::List => {
            // Список события выбирается только среди списков событий: тип
            // элемента при создании события не переключается.
            if editor.allows_list_switch() && kind != ListKind::Events {
                // Создание из меню и пункт черновика без списка: «📋 Список»
                // переключает и тип, поэтому показаны все списки.
                let household_id = ctx.household()?.id;
                let mut lists = lists::list(&mut *ctx.conn, household_id).await?;
                lists.retain(|list| !list.is_archived && list.kind != ListKind::Events);
                lists.sort_by_key(|list| list.kind != ListKind::Tasks);
                for list in lists {
                    let icon = match list.kind {
                        ListKind::Tasks => "📋",
                        ListKind::Shopping => "🛒",
                        ListKind::Checklist => "☑️",
                        ListKind::Events => "🗓",
                    };
                    let mark = if list.id == editor.list_id {
                        "● "
                    } else {
                        ""
                    };
                    ui = ui.row(vec![choice(
                        format!("{mark}{icon} {}", clip(&list.name, 40)),
                        Choice::List(list.id),
                    )]);
                }
            } else {
                for list in super::lists_of_kind(ctx, kind).await? {
                    let mark = if list.id == editor.list_id {
                        "● "
                    } else {
                        ""
                    };
                    let icon = if list.kind == ListKind::Events {
                        "🗓 "
                    } else {
                        ""
                    };
                    ui = ui.row(vec![choice(
                        format!("{mark}{icon}{}", clip(&list.name, 40)),
                        Choice::List(list.id),
                    )]);
                }
            }
        }
        Step::Due | Step::End | Step::Priority | Step::Assignee | Step::Tags | Step::Subtasks => {
            ui = choice_buttons(ctx, ui, step, &editor.draft, kind).await?;
        }
        Step::Recurrence => {
            ui = recurrence_buttons(ui, editor);
        }
        Step::Reminder => {
            ui = reminder_buttons(ui, editor);
        }
        Step::Quantity => {
            ui = ui.row(vec![
                choice("1", Choice::Quantity(1.0)),
                choice("2", Choice::Quantity(2.0)),
                choice("3", Choice::Quantity(3.0)),
                choice("5", Choice::Quantity(5.0)),
            ]);
        }
        Step::Unit => {
            ui = units_row(ui);
        }
        Step::Interval => {
            ui = ui.row(vec![
                choice("Каждый раз", Choice::Interval(1)),
                choice("Через раз", Choice::Interval(2)),
            ]);
        }
        Step::Category => {
            let household_id = ctx.household()?.id;
            let categories = shopping::list_categories(&mut *ctx.conn, household_id).await?;
            let (start, end, page, pages) = page_bounds(categories.len(), editor.category_page);
            for cat in &categories[start..end] {
                let mark = if editor.draft.category_id == Field::Value(cat.id) {
                    "✓ "
                } else {
                    ""
                };
                ui = ui.row(vec![choice(
                    format!("{mark}{}", clip(&cat.name, 34)),
                    Choice::Category(Some(cat.id)),
                )]);
            }
            if pages > 1 {
                let mut nav = Vec::new();
                if page > 0 {
                    nav.push(button(
                        "←",
                        FormAct::CategoryPage(u32::try_from(page - 1).unwrap_or(0)),
                    ));
                }
                if page + 1 < pages {
                    nav.push(button(
                        "→",
                        FormAct::CategoryPage(u32::try_from(page + 1).unwrap_or(0)),
                    ));
                }
                ui = ui
                    .text(format!("Страница {} из {pages}", page + 1))
                    .row(nav);
            }
            let clear_mark = if editor.draft.category_id == Field::Null {
                "✓ "
            } else {
                ""
            };
            ui = ui.row(vec![choice(
                format!("{clear_mark}{}", ru::SHOPPING_CLEAR_CATEGORY_BUTTON),
                Choice::Category(None),
            )]);
        }
        Step::Title
        | Step::DueText
        | Step::EndText
        | Step::NewTag
        | Step::Weekdays
        | Step::MonthRule
        | Step::RemindAtText
        | Step::Notes => {}
    }

    if matches!(
        step,
        Step::Tags | Step::Subtasks | Step::Weekdays | Step::Recurrence | Step::Reminder
    ) {
        ui = ui.row(vec![button(ru::APPLY_BUTTON, FormAct::Done)]);
    }
    let mut footer = vec![button(ru::BACK_BUTTON, FormAct::Back)];
    if step == Step::Title
        && editor.is_new()
        && editor.field_back.is_none()
        && editor.field_backup.is_none()
    {
        // Начало создания: с первого поля «Название» можно отказаться целиком.
        footer.push(button("✖ Отмена", FormAct::Cancel));
    }
    if screen.depth() > 2 {
        footer.push(crate::telegram::rich::button(
            ru::MENU_BUTTON,
            Action::Go { to: Screen::Menu },
        ));
    }
    Ok(ui.row(footer))
}

/// Пресеты смещений напоминаний (до 7 дней), минуты.
const REMINDER_OFFSET_PRESETS: [u16; 8] = [5, 15, 30, 60, 180, 1440, 4320, 10_080];

fn reminder_buttons(mut ui: Ui, editor: &Editor) -> Ui {
    let draft = &editor.draft;
    let mark = |mode: ItemReminderMode| {
        if draft.reminder_mode == mode {
            "● "
        } else {
            ""
        }
    };
    ui = ui
        .row(vec![
            choice(
                format!("{}По настройкам", mark(ItemReminderMode::Default)),
                Choice::ReminderMode(ItemReminderMode::Default),
            ),
            choice(
                format!("{}Без напоминаний", mark(ItemReminderMode::Mute)),
                Choice::ReminderMode(ItemReminderMode::Mute),
            ),
        ])
        .row(vec![choice(
            format!("{}Свои пороги", mark(ItemReminderMode::Custom)),
            Choice::ReminderMode(ItemReminderMode::Custom),
        )]);

    if draft.reminder_mode == ItemReminderMode::Custom {
        for chunk in REMINDER_OFFSET_PRESETS.chunks(3) {
            ui = ui.row(
                chunk
                    .iter()
                    .map(|&minutes| {
                        let m = if draft.reminder_offsets.contains(&minutes) {
                            "✓ "
                        } else {
                            ""
                        };
                        choice(
                            format!("{m}{}", ru::lead_time_label(minutes)),
                            Choice::ReminderOffsetToggle(minutes),
                        )
                    })
                    .collect(),
            );
        }
        let non_preset: Vec<u16> = draft
            .reminder_offsets
            .iter()
            .copied()
            .filter(|m| !REMINDER_OFFSET_PRESETS.contains(m))
            .collect();
        for chunk in non_preset.chunks(3) {
            ui = ui.row(
                chunk
                    .iter()
                    .map(|&minutes| {
                        choice(
                            format!("✓ {}", ru::lead_time_label(minutes)),
                            Choice::ReminderOffsetToggle(minutes),
                        )
                    })
                    .collect(),
            );
        }
    }

    if draft.reminder_mode != ItemReminderMode::Mute {
        let mut row = vec![button("⏰ Точное время", FormAct::Go(Step::RemindAtText))];
        if draft.remind_at.is_some() {
            row.push(choice("✖ Убрать время", Choice::RemindAtClear));
        }
        ui = ui.row(row);
    }

    ui
}

fn reminder_draft_problem(draft: &ItemDraft) -> Option<String> {
    if draft.reminder_mode == ItemReminderMode::Custom && draft.reminder_offsets.is_empty() {
        return Some("Выберите хотя бы один порог или смените режим напоминаний.".to_owned());
    }
    None
}

fn recurrence_buttons(mut ui: Ui, editor: &Editor) -> Ui {
    ui = ui
        .row(vec![choice("Не повторять", Choice::Freq(None))])
        .row(vec![
            choice("Каждый день", Choice::Freq(Some(RecurrenceFreq::Daily))),
            choice("Каждую неделю", Choice::Freq(Some(RecurrenceFreq::Weekly))),
        ])
        .row(vec![
            choice("Каждый месяц", Choice::Freq(Some(RecurrenceFreq::Monthly))),
            choice("Каждый год", Choice::Freq(Some(RecurrenceFreq::Yearly))),
        ]);

    let Some(rule) = editor.draft.recurrence.as_ref() else {
        return ui;
    };
    match rule.freq {
        RecurrenceFreq::Weekly => {
            let buttons: Vec<Button<Action>> = (1..=7_i16)
                .map(|day| {
                    let mark = if rule.weekdays.contains(&day) {
                        "✓ "
                    } else {
                        ""
                    };
                    choice(
                        format!(
                            "{mark}{}",
                            ru::weekday_short(u32::try_from(day).unwrap_or(1))
                        ),
                        Choice::Weekday(day),
                    )
                })
                .collect();
            for chunk in buttons.chunks(4) {
                ui = ui.row(chunk.to_vec());
            }
        }
        RecurrenceFreq::Monthly => {
            let current = rule.month_rule;
            let mark = |value: MonthRule| {
                if current == Some(value) { "✓ " } else { "" }
            };
            ui = ui.row(vec![
                choice(
                    format!("{}В этот день месяца", mark(MonthRule::AnchorDay)),
                    Choice::MonthRule(MonthRule::AnchorDay),
                ),
                choice(
                    format!("{}В последний день", mark(MonthRule::LastDay)),
                    Choice::MonthRule(MonthRule::LastDay),
                ),
            ]);
        }
        RecurrenceFreq::Daily | RecurrenceFreq::Yearly => {}
    }

    ui = ui
        .row(vec![
            choice("Каждый раз", Choice::Interval(1)),
            choice("Через раз", Choice::Interval(2)),
        ])
        .row(vec![button("Другой интервал", FormAct::Go(Step::Interval))]);
    ui
}

/// Значения полей текстом: изменённые видны сразу, ещё до сохранения.
async fn values(ctx: &mut Ctx<'_>, editor: &Editor, kind: ListKind) -> Result<Vec<String>, Fail> {
    let draft = &editor.draft;
    let is_shopping = kind == ListKind::Shopping;
    let shopping_like = !matches!(kind, ListKind::Tasks | ListKind::Events);
    let events = kind == ListKind::Events;
    let title = if draft.title.trim().is_empty() {
        "(без названия)".to_owned()
    } else {
        clip(&draft.title, 80)
    };
    let mut lines = vec![format!("Название: {title}")];
    if shopping_like {
        lines.push(format!(
            "Количество: {}",
            ru::quantity_label(
                draft.quantity.unwrap_or(1.0),
                draft.unit.as_deref().or(Some("шт"))
            )
        ));
        lines.push(format!(
            "Единица: {}",
            clip(draft.unit.as_deref().unwrap_or("шт"), 16)
        ));
        if is_shopping {
            lines.push(format!(
                "Отдел: {}",
                category_label(ctx, &draft.category_id).await?
            ));
        }
        lines.push(format!(
            "Заметка: {}",
            draft
                .notes
                .as_deref()
                .map_or_else(|| "—".to_owned(), |notes| clip(notes, 60))
        ));
    } else if events {
        let (due_at, due_date) = draft.due(ctx.tz)?;
        lines.push(match ru::due_label(due_at, due_date, ctx.tz, ctx.now) {
            Some(start) => format!("Начало: {}", ru::capitalize(&start)),
            None => "Начало: без начала".to_owned(),
        });
        let (end_at, end_date) = draft.end(ctx.tz)?;
        lines.push(match ru::due_label(end_at, end_date, ctx.tz, ctx.now) {
            Some(end) => format!("Конец: {}", ru::capitalize(&end)),
            None => "Конец: без конца".to_owned(),
        });
        lines.push(format!(
            "Повторение: {}",
            draft
                .recurrence
                .as_ref()
                .map_or_else(|| "нет".to_owned(), describe_recurrence_draft)
        ));
        lines.push(format!(
            "Теги: {}",
            if draft.tags.is_empty() {
                "нет".to_owned()
            } else {
                clip(&draft.tags.join(", "), 80)
            }
        ));
        lines.push(format!(
            "Заметка: {}",
            draft
                .notes
                .as_deref()
                .map_or_else(|| "—".to_owned(), |notes| clip(notes, 60))
        ));
        if !editor.is_draft_item() {
            let summary = reminder_summary(
                draft.reminder_mode,
                &draft.reminder_offsets,
                draft.remind_at,
                ctx.tz,
                ctx.now,
            )
            .unwrap_or_else(|| "по настройкам".to_owned());
            lines.push(format!("Напоминания: {summary}"));
        }
    } else {
        let (due_at, due_date) = draft.due(ctx.tz)?;
        match ru::due_label(due_at, due_date, ctx.tz, ctx.now) {
            Some(due) => lines.push(format!("Срок: {}", ru::capitalize(&due))),
            None => lines.push("Срок: без срока".to_owned()),
        }
        lines.push(format!("Приоритет: {}", priority_label(draft.priority)));
        lines.push(format!(
            "Теги: {}",
            if draft.tags.is_empty() {
                "нет".to_owned()
            } else {
                clip(&draft.tags.join(", "), 80)
            }
        ));
        lines.push(format!(
            "Подзадачи: {}",
            if draft.subtasks.is_empty() {
                "нет".to_owned()
            } else {
                clip(
                    &draft
                        .subtasks
                        .iter()
                        .map(|subtask| subtask.title.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    80,
                )
            }
        ));
        lines.push(format!(
            "Повторение: {}",
            draft
                .recurrence
                .as_ref()
                .map_or_else(|| "нет".to_owned(), describe_recurrence_draft)
        ));
        if !editor.is_draft_item() {
            let summary = reminder_summary(
                draft.reminder_mode,
                &draft.reminder_offsets,
                draft.remind_at,
                ctx.tz,
                ctx.now,
            )
            .unwrap_or_else(|| "по настройкам".to_owned());
            lines.push(format!("Напоминания: {summary}"));
        }
        lines.push(format!(
            "Описание: {}",
            draft
                .notes
                .as_deref()
                .map_or_else(|| "—".to_owned(), |notes| clip(notes, 60))
        ));
    }
    let assignee_label = if events {
        "Чьё событие"
    } else {
        "Исполнитель"
    };
    lines.push(format!(
        "{assignee_label}: {}",
        match draft.assignee {
            Some(id) => {
                let household_id = ctx.household()?.id;
                match users::get(&mut *ctx.conn, household_id, id).await {
                    Ok(user) => clip(&user.display_name, 40),
                    Err(DomainError::NotFound) => "—".to_owned(),
                    Err(error) => return Err(Fail::Infra(into_sqlx(error))),
                }
            }
            None => "—".to_owned(),
        }
    ));
    let list = list_of_editor(ctx, editor).await?;
    lines.push(format!("Список: {}", clip(&list.name, 40)));
    Ok(lines)
}

/// Сравнить значение поля черновика со снимком.
fn value_eq(
    field: EditorField,
    draft: &ItemDraft,
    list_id: Uuid,
    snapshot: &ItemSnapshot,
    timezone: chrono_tz::Tz,
) -> Result<bool, DomainError> {
    Ok(match field {
        EditorField::Title => draft.title == snapshot.title,
        EditorField::Due => draft.due(timezone)? == (snapshot.due_at, snapshot.due_date),
        EditorField::End => draft.end(timezone)? == (snapshot.end_at, snapshot.end_date),
        EditorField::Priority => draft.priority == snapshot.priority,
        EditorField::Assignee => draft.assignee == snapshot.assignee,
        EditorField::Tags => sorted(&draft.tags) == sorted(&snapshot.tags),
        EditorField::Subtasks => draft.subtasks == snapshot.subtasks,
        EditorField::Recurrence => {
            draft_rule_eq(draft.recurrence.as_ref(), snapshot.recurrence.as_ref())
        }
        EditorField::Notes => draft.notes == snapshot.notes,
        EditorField::List => list_id == snapshot.list_id,
        EditorField::Quantity => draft.quantity == snapshot.quantity,
        EditorField::Unit => draft.unit == snapshot.unit,
        EditorField::Category => match draft.category_id {
            crate::domain::models::Field::Missing => true,
            crate::domain::models::Field::Null => snapshot.category_id.is_none(),
            crate::domain::models::Field::Value(id) => snapshot.category_id == Some(id),
        },
        EditorField::Reminder => {
            draft.reminder_mode == snapshot.reminder_mode
                && normalized_reminder_offsets(draft.reminder_mode, &draft.reminder_offsets)
                    == snapshot.reminder_offsets.as_deref().map(sorted_offsets)
                && draft.remind_at == snapshot.remind_at
        }
    })
}

fn sorted_offsets(offsets: &[u16]) -> Vec<u16> {
    let mut v = offsets.to_vec();
    v.sort_unstable_by(|a, b| b.cmp(a));
    v.dedup();
    v
}

fn normalized_reminder_offsets(mode: ItemReminderMode, offsets: &[u16]) -> Option<Vec<u16>> {
    (mode == ItemReminderMode::Custom).then(|| sorted_offsets(offsets))
}

fn sorted(tags: &[String]) -> Vec<String> {
    let mut sorted = tags.to_vec();
    sorted.sort_unstable();
    sorted
}

/// Правило из черновика совпадает с сохранённым, если не считать слот
/// вхождения.
fn draft_rule_eq(ours: Option<&RecurrenceDraft>, saved: Option<&Recurrence>) -> bool {
    match (ours, saved) {
        (None, None) => true,
        (Some(ours), Some(saved)) => {
            ours.freq == saved.freq
                && ours.interval == saved.interval
                && ours.weekdays == saved.byweekday
                && ours.month_rule == saved.month_rule
        }
        _ => false,
    }
}

/// Поля `touched`, значения которых действительно отличаются от снимка.
fn changed_fields(
    editor: &Editor,
    base: &ItemSnapshot,
    timezone: chrono_tz::Tz,
) -> Result<BTreeSet<EditorField>, DomainError> {
    let mut changed = BTreeSet::new();
    for field in &editor.touched {
        if !value_eq(*field, &editor.draft, editor.list_id, base, timezone)? {
            changed.insert(*field);
        }
    }
    Ok(changed)
}

fn current_differs(field: EditorField, current: &ItemSnapshot, base: &ItemSnapshot) -> bool {
    match field {
        EditorField::Title => current.title != base.title,
        EditorField::Due => (current.due_at, current.due_date) != (base.due_at, base.due_date),
        EditorField::End => (current.end_at, current.end_date) != (base.end_at, base.end_date),
        EditorField::Priority => current.priority != base.priority,
        EditorField::Assignee => current.assignee != base.assignee,
        EditorField::Tags => sorted(&current.tags) != sorted(&base.tags),
        EditorField::Subtasks => current.subtasks != base.subtasks,
        EditorField::Recurrence => {
            rule_changed(current.recurrence.as_ref(), base.recurrence.as_ref())
        }
        EditorField::Notes => current.notes != base.notes,
        EditorField::List => current.list_id != base.list_id,
        EditorField::Quantity => current.quantity != base.quantity,
        EditorField::Unit => current.unit != base.unit,
        EditorField::Category => current.category_id != base.category_id,
        EditorField::Reminder => {
            current.reminder_mode != base.reminder_mode
                || current.reminder_offsets != base.reminder_offsets
                || current.remind_at != base.remind_at
        }
    }
}

/// Поля `touched`, которые другой участник изменил с момента открытия и по
/// которым наше значение отличается от текущего.
fn conflicts(
    editor: &Editor,
    current: &ItemSnapshot,
    base: &ItemSnapshot,
    changed: &BTreeSet<EditorField>,
    timezone: chrono_tz::Tz,
) -> Result<BTreeSet<EditorField>, DomainError> {
    let mut conflicts = BTreeSet::new();
    for field in changed {
        let current_changed = current_differs(*field, current, base);
        let ours_equals_current =
            value_eq(*field, &editor.draft, editor.list_id, current, timezone)?;
        if current_changed && !ours_equals_current {
            conflicts.insert(*field);
        }
    }
    Ok(conflicts)
}

/// Принять значение поля из снимка, который видел пользователь: после
/// «Оставить мой» базой этого поля становится текущее значение на экране
/// конфликта, иначе чужая правка снова всплывёт конфликтом.
fn adopt(base: &mut ItemSnapshot, seen: &ItemSnapshot, field: EditorField) {
    match field {
        EditorField::Title => base.title.clone_from(&seen.title),
        EditorField::Due => {
            base.due_at = seen.due_at;
            base.due_date = seen.due_date;
        }
        EditorField::End => {
            base.end_at = seen.end_at;
            base.end_date = seen.end_date;
        }
        EditorField::Priority => base.priority = seen.priority,
        EditorField::Assignee => base.assignee = seen.assignee,
        EditorField::Tags => base.tags.clone_from(&seen.tags),
        EditorField::Subtasks => base.subtasks.clone_from(&seen.subtasks),
        EditorField::Recurrence => base.recurrence.clone_from(&seen.recurrence),
        EditorField::Notes => base.notes.clone_from(&seen.notes),
        EditorField::List => base.list_id = seen.list_id,
        EditorField::Quantity => base.quantity = seen.quantity,
        EditorField::Unit => base.unit.clone_from(&seen.unit),
        EditorField::Category => base.category_id = seen.category_id,
        EditorField::Reminder => {
            base.reminder_mode = seen.reminder_mode;
            base.reminder_offsets.clone_from(&seen.reminder_offsets);
            base.remind_at = seen.remind_at;
        }
    }
}

/// Подставить в черновик значение поля из снимка, который пользователь видел
/// на экране конфликта: «Оставить текущий» должен показывать ровно то, что
/// будет записано.
fn restore(
    draft: &mut ItemDraft,
    list_id: &mut Uuid,
    seen: &ItemSnapshot,
    seen_draft: &ItemDraft,
    field: EditorField,
) {
    match field {
        EditorField::Title => draft.title.clone_from(&seen.title),
        EditorField::Due => {
            draft.date = seen_draft.date;
            draft.time = seen_draft.time;
        }
        EditorField::End => {
            draft.end_date = seen_draft.end_date;
            draft.end_time = seen_draft.end_time;
        }
        EditorField::Priority => draft.priority = seen.priority,
        EditorField::Assignee => draft.assignee = seen.assignee,
        EditorField::Tags => draft.tags.clone_from(&seen.tags),
        EditorField::Subtasks => draft.subtasks.clone_from(&seen.subtasks),
        EditorField::Recurrence => draft.recurrence.clone_from(&seen_draft.recurrence),
        EditorField::Notes => draft.notes.clone_from(&seen.notes),
        EditorField::List => *list_id = seen.list_id,
        EditorField::Quantity => draft.quantity = seen.quantity,
        EditorField::Unit => draft.unit.clone_from(&seen.unit),
        EditorField::Category => {
            draft.category_id = seen.category_id.map_or(
                crate::domain::models::Field::Null,
                crate::domain::models::Field::Value,
            );
        }
        EditorField::Reminder => {
            draft.reminder_mode = seen_draft.reminder_mode;
            draft
                .reminder_offsets
                .clone_from(&seen_draft.reminder_offsets);
            draft.remind_at = seen_draft.remind_at;
        }
    }
}

/// «💾 Сохранить»: создание, слияние правки по `touched` или запись пункта
/// черновика.
async fn save(ctx: &mut Ctx<'_>, editor: Editor, allow_duplicate: bool) -> Result<(), Fail> {
    match &editor.target {
        EditorTarget::New { .. } => save_new(ctx, editor, allow_duplicate).await,
        EditorTarget::Item { item_id, base, .. } => {
            let item_id = *item_id;
            let base = base.as_ref().clone();
            save_item(ctx, editor, item_id, base).await
        }
        EditorTarget::DraftItem {
            draft_id,
            index,
            list_missing,
            ..
        } => {
            let draft_id = *draft_id;
            let index = *index;
            if *list_missing && !editor.touched.contains(&EditorField::List) {
                let mut editor = editor;
                editor.error = Some("Выберите список.".to_owned());
                editor.field = Some(Step::List);
                return show(ctx, editor).await;
            }
            save_draft(ctx, editor, draft_id, index).await
        }
    }
}

/// Конфликты, затем один `items::update` по `touched` (с повтором при гонке).
async fn save_item(
    ctx: &mut Ctx<'_>,
    mut editor: Editor,
    item_id: Uuid,
    base: ItemSnapshot,
) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let list = lists::get_visible(&mut *ctx.conn, household_id, editor.list_id).await?;
    if let Some((message, field)) = event_draft_problem(&editor, list.kind, ctx.tz)? {
        editor.error = Some(message);
        editor.field = field;
        return show(ctx, editor).await;
    }
    if matches!(list.kind, ListKind::Tasks | ListKind::Events)
        && let Some(message) = reminder_draft_problem(&editor.draft)
    {
        editor.error = Some(message);
        editor.field = Some(Step::Reminder);
        return show(ctx, editor).await;
    }
    let back = editor.back();
    let timezone = ctx.tz;
    let attempt = {
        let mut backend = DbSaveBackend {
            ctx: &mut *ctx,
            item_id,
        };
        save_with_retry(&mut editor, &base, timezone, &mut backend).await?
    };
    finish_save(ctx, editor, back, attempt).await
}

/// Проблема черновика события, которую нужно объяснить до записи.
///
/// У события обязательно начало, конец того же вида, что начало, и не раньше
/// него, если конец в редакторе изменили. Проверка общая для создания и правки:
/// домен отвергает те же значения, но отвечает общим сообщением, а редактор
/// должен назвать причину.
fn event_draft_problem(
    editor: &Editor,
    kind: ListKind,
    timezone: chrono_tz::Tz,
) -> Result<Option<(String, Option<Step>)>, DomainError> {
    if kind != ListKind::Events {
        return Ok(None);
    }
    let draft = &editor.draft;
    if draft.date.is_none() {
        return Ok(Some((
            "Укажите начало события.".to_owned(),
            Some(Step::Due),
        )));
    }
    // Конец того же вида, что начало: у вседневного события время не имеет
    // смысла, а событию со временем нужен момент, а не дата.
    if draft.time.is_none() && draft.end_time.is_some() {
        return Ok(Some((
            "У события без времени конец задаётся датой.".to_owned(),
            Some(Step::End),
        )));
    }
    if draft.time.is_some() && draft.end_date.is_some() && draft.end_time.is_none() {
        return Ok(Some((
            "Для события со временем укажите время конца.".to_owned(),
            Some(Step::End),
        )));
    }
    // Конец не меняли — в патч уходит только начало, а домен сдвинет конец,
    // сохранив длительность. Проверять «конец раньше начала» не на чем.
    // Сравниваем со снимком, а не с `touched`: открытый и закрытый шаг «Конец»
    // с прежним значением в патч не попадает. У создания снимка нет.
    let end_changed = match &editor.target {
        EditorTarget::Item { base, .. } => {
            !value_eq(EditorField::End, draft, editor.list_id, base, timezone)?
        }
        EditorTarget::New { .. } | EditorTarget::DraftItem { .. } => true,
    };
    if !end_changed {
        return Ok(None);
    }
    let (due_at, due_date) = draft.due(timezone)?;
    let (end_at, end_date) = draft.end(timezone)?;
    let ends_before_start = match (due_at, due_date, end_at, end_date) {
        (Some(start), _, Some(end), _) => end <= start,
        (_, Some(start), _, Some(end)) => end < start,
        _ => false,
    };
    if ends_before_start {
        return Ok(Some(("Конец раньше начала.".to_owned(), None)));
    }
    Ok(None)
}

/// Создать элемент из редактора.
async fn save_new(
    ctx: &mut Ctx<'_>,
    mut editor: Editor,
    allow_duplicate: bool,
) -> Result<(), Fail> {
    let household = ctx.household()?.clone();
    let actor = ctx.actor()?;
    if allow_duplicate {
        editor.duplicate = None;
    }
    let list = lists::get_visible(&mut *ctx.conn, household.id, editor.list_id).await?;
    let events = list.kind == ListKind::Events;
    let shopping = !matches!(list.kind, ListKind::Tasks | ListKind::Events);

    if editor.draft.title.trim().is_empty() {
        editor.error = Some("Название не может быть пустым.".to_owned());
        editor.field = Some(Step::Title);
        return show(ctx, editor).await;
    }
    if let Some((message, field)) = event_draft_problem(&editor, list.kind, ctx.tz)? {
        editor.error = Some(message);
        editor.field = field;
        return show(ctx, editor).await;
    }
    if !shopping && let Some(message) = reminder_draft_problem(&editor.draft) {
        editor.error = Some(message);
        editor.field = Some(Step::Reminder);
        return show(ctx, editor).await;
    }
    let (due_at, due_date) = editor.draft.due(ctx.tz)?;
    if due_at.is_some_and(|at| at < ctx.now) || due_date.is_some_and(|date| date < today(ctx)) {
        editor.error = Some(if events {
            "Начало уже прошло.".to_owned()
        } else {
            "Срок уже прошёл.".to_owned()
        });
        editor.field = Some(Step::Due);
        return show(ctx, editor).await;
    }
    if shopping
        && !allow_duplicate
        && let Some(existing) =
            super::actions::find_duplicate(ctx, &list, &editor.draft.title).await?
    {
        editor.duplicate = Some(existing);
        return show(ctx, editor).await;
    }

    let new_item = editor.draft.to_new_item(list.id, ctx.tz, list.kind)?;
    let validated = match validate_new_item(list.kind, &household.timezone, new_item, today(ctx)) {
        Ok(validated) => validated,
        Err(_) => {
            editor.error = Some("Не получилось сохранить: проверьте введённые данные.".to_owned());
            editor.field = None;
            return show(ctx, editor).await;
        }
    };
    let assignee = editor.draft.assignee;
    items::create(
        &mut *ctx.conn,
        household.id,
        &actor,
        list.id,
        validated,
        assignee,
        ctx.now,
    )
    .await?;

    let back = editor.back();
    super::clear(ctx).await?;
    ctx.banner("Добавлено");
    ctx.present(created_screen(&back, list.id)).await
}

/// Записать пункт в черновик, перепроверить его и вернуться к карточке.
async fn save_draft(
    ctx: &mut Ctx<'_>,
    mut editor: Editor,
    draft_id: Uuid,
    index: usize,
) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let list = lists::get_visible(&mut *ctx.conn, household_id, editor.list_id).await?;
    // Поля события проверяются теми же правилами, что при создании: домен
    // отверг бы их общим сообщением, а редактор должен назвать причину.
    if let Some((message, field)) = event_draft_problem(&editor, list.kind, ctx.tz)? {
        editor.error = Some(message);
        editor.field = field;
        return show(ctx, editor).await;
    }
    crate::telegram::bot::capture::save_draft_item(
        ctx,
        draft_id,
        index,
        editor.list_id,
        &editor.draft,
    )
    .await?;
    super::clear(ctx).await?;
    ctx.toast("Изменено");
    ctx.present(Screen::Draft { draft_id }).await
}

/// Куда вернуть после создания: в сохранённый список с прежним режимом.
fn created_screen(back: &Screen, list_id: Uuid) -> Screen {
    match back {
        Screen::List {
            edit, from_lists, ..
        } => Screen::List {
            list_id,
            page: 0,
            edit: *edit,
            from_lists: *from_lists,
        },
        Screen::Agenda { list, page } => Screen::Agenda {
            list: *list,
            page: *page,
        },
        _ => Screen::List {
            list_id,
            page: 0,
            edit: false,
            from_lists: false,
        },
    }
}

/// Результат записи редактором.
enum WriteOutcome {
    Saved,
    Validation,
    Conflict,
}

/// Итог попытки сохранить редактор.
enum SaveAttempt {
    /// Менять нечего.
    NothingChanged,
    /// Запись прошла.
    Saved,
    /// Домен отверг значения.
    Validation,
    /// Показан экран конфликта; `editor` уже содержит поля и снимок.
    Conflict,
}

/// Источник данных для записи: чтение свежего элемента и сама запись.
/// Отдельный тип позволяет проверить повтор конфликта без базы.
trait SaveBackend {
    async fn load(&mut self) -> Result<Item, Fail>;
    async fn write(
        &mut self,
        editor: &Editor,
        changed: &BTreeSet<EditorField>,
        current: &Item,
    ) -> Result<WriteOutcome, Fail>;
}

/// Боевой источник: читает и пишет через `Ctx`.
struct DbSaveBackend<'a, 'c> {
    ctx: &'a mut Ctx<'c>,
    item_id: Uuid,
}

impl SaveBackend for DbSaveBackend<'_, '_> {
    async fn load(&mut self) -> Result<Item, Fail> {
        let household_id = self.ctx.household()?.id;
        Ok(items::get(&mut *self.ctx.conn, household_id, self.item_id).await?)
    }

    async fn write(
        &mut self,
        editor: &Editor,
        changed: &BTreeSet<EditorField>,
        current: &Item,
    ) -> Result<WriteOutcome, Fail> {
        write(self.ctx, editor, current, changed).await
    }
}

/// Сохранить редактор: конфликты по `touched`, один повтор при гонке записи.
///
/// Если после повтора конфликт снова пришёл из-за изменения нетронутых полей,
/// экран не показываем — повторяем запись по свежей версии, пока не останется
/// реальных расхождений.
async fn save_with_retry<B: SaveBackend>(
    editor: &mut Editor,
    base: &ItemSnapshot,
    timezone: chrono_tz::Tz,
    backend: &mut B,
) -> Result<SaveAttempt, Fail> {
    let mut retried = false;
    loop {
        let current = backend.load().await?;
        let current_snapshot = ItemSnapshot::from_item(&current);
        let changed = changed_fields(editor, base, timezone)?;
        if changed.is_empty() {
            return Ok(SaveAttempt::NothingChanged);
        }
        let next = conflicts(editor, &current_snapshot, base, &changed, timezone)?;
        if !next.is_empty() {
            editor.conflict = Some(next);
            editor.conflict_seen = Some(Box::new(current_snapshot));
            return Ok(SaveAttempt::Conflict);
        }
        match backend.write(editor, &changed, &current).await? {
            WriteOutcome::Saved => return Ok(SaveAttempt::Saved),
            WriteOutcome::Validation => return Ok(SaveAttempt::Validation),
            WriteOutcome::Conflict => {
                if !retried {
                    retried = true;
                    continue;
                }
                // Перечитываем: снимок перед записью мог устареть.
                let current = backend.load().await?;
                let fresh = ItemSnapshot::from_item(&current);
                let changed = changed_fields(editor, base, timezone)?;
                let fields = conflicts(editor, &fresh, base, &changed, timezone)?;
                if fields.is_empty() {
                    // Изменили нетронутое поле: повторяем запись, а не
                    // показываем пустой экран конфликта.
                    continue;
                }
                editor.conflict = Some(fields);
                editor.conflict_seen = Some(Box::new(fresh));
                return Ok(SaveAttempt::Conflict);
            }
        }
    }
}

/// Показать итог сохранения редактора.
async fn finish_save(
    ctx: &mut Ctx<'_>,
    mut editor: Editor,
    back: Screen,
    attempt: SaveAttempt,
) -> Result<(), Fail> {
    match attempt {
        SaveAttempt::NothingChanged => {
            super::clear(ctx).await?;
            ctx.present(back).await
        }
        SaveAttempt::Saved => {
            super::clear(ctx).await?;
            ctx.banner("Сохранено");
            ctx.present(back).await
        }
        SaveAttempt::Validation => {
            editor.error = Some("Проверьте введённые значения.".to_owned());
            show(ctx, editor).await
        }
        SaveAttempt::Conflict => show(ctx, editor).await,
    }
}

/// Записать изменения одним `items::update`.
async fn write(
    ctx: &mut Ctx<'_>,
    editor: &Editor,
    current: &Item,
    changed: &BTreeSet<EditorField>,
) -> Result<WriteOutcome, Fail> {
    let household = ctx.household()?.clone();
    let actor = ctx.actor()?;
    let target_list_id = if changed.contains(&EditorField::List) {
        editor.list_id
    } else {
        current.list_id
    };
    let target_list = lists::get(&mut *ctx.conn, household.id, target_list_id).await?;
    let mut patch = ItemPatch::default();
    for field in changed {
        match field {
            EditorField::List => patch.list_id = Some(editor.list_id),
            EditorField::Due => {
                apply_due_patch(&mut patch, &editor.draft, current, ctx.tz)?;
            }
            EditorField::End => {
                apply_end_patch(&mut patch, &editor.draft, current, ctx.tz)?;
            }
            EditorField::Category => {
                if target_list.kind == ListKind::Shopping {
                    patch.category_id = editor.draft.category_id.clone();
                }
            }
            EditorField::Reminder => {
                if matches!(target_list.kind, ListKind::Tasks | ListKind::Events) {
                    merge(&mut patch, editor.draft.patch_for(Step::Reminder, ctx.tz)?);
                }
            }
            _ => merge(&mut patch, editor.draft.patch_for(field.step(), ctx.tz)?),
        }
    }

    let saved = items::update(
        &mut *ctx.conn,
        household.id,
        &actor,
        current.id,
        current.version,
        patch,
        &household.timezone,
        ctx.now,
    )
    .await;
    match saved {
        Ok(_) => Ok(WriteOutcome::Saved),
        Err(DomainError::Validation(_)) => Ok(WriteOutcome::Validation),
        Err(DomainError::Conflict { .. }) => Ok(WriteOutcome::Conflict),
        Err(error) => Err(error.into()),
    }
}

/// Срок с учётом текущего значения: «Без срока» очищает только то, что
/// действительно задано, и не передаёт `null` в оба поля сразу.
fn apply_due_patch(
    patch: &mut ItemPatch,
    draft: &ItemDraft,
    current: &Item,
    timezone: chrono_tz::Tz,
) -> Result<(), DomainError> {
    let (due_at, due_date) = draft.due(timezone)?;
    match (due_at, due_date) {
        (Some(at), _) => patch.due_at = Field::Value(at),
        (None, Some(date)) => patch.due_date = Field::Value(date),
        (None, None) => {
            if current.due_at.is_some() {
                patch.due_at = Field::Null;
            }
            if current.due_date.is_some() {
                patch.due_date = Field::Null;
            }
        }
    }
    Ok(())
}

/// Конец с учётом текущего значения: «Без конца» очищает только то, что
/// действительно задано, и не передаёт `null` в оба поля сразу.
fn apply_end_patch(
    patch: &mut ItemPatch,
    draft: &ItemDraft,
    current: &Item,
    timezone: chrono_tz::Tz,
) -> Result<(), DomainError> {
    let (end_at, end_date) = draft.end(timezone)?;
    match (end_at, end_date) {
        (Some(at), _) => patch.end_at = Field::Value(at),
        (None, Some(date)) => patch.end_date = Field::Value(date),
        (None, None) => {
            if current.end_at.is_some() {
                patch.end_at = Field::Null;
            }
            if current.end_date.is_some() {
                patch.end_date = Field::Null;
            }
        }
    }
    Ok(())
}

fn merge(target: &mut ItemPatch, source: ItemPatch) {
    // Деструктуризация без `..`: новое поле `ItemPatch` не потеряется молча,
    // а сломает сборку.
    let ItemPatch {
        title,
        notes,
        priority,
        due_at,
        due_date,
        end_at,
        end_date,
        assignee_user_id,
        quantity,
        unit,
        tags,
        subtasks,
        recurrence,
        list_id,
        category_id,
        reminder_mode,
        reminder_offsets,
        remind_at,
    } = source;
    if !category_id.is_missing() {
        target.category_id = category_id;
    }
    if !reminder_mode.is_missing() {
        target.reminder_mode = reminder_mode;
    }
    if !reminder_offsets.is_missing() {
        target.reminder_offsets = reminder_offsets;
    }
    if !remind_at.is_missing() {
        target.remind_at = remind_at;
    }
    if title.is_some() {
        target.title = title;
    }
    if !notes.is_missing() {
        target.notes = notes;
    }
    if priority.is_some() {
        target.priority = priority;
    }
    if !due_at.is_missing() {
        target.due_at = due_at;
    }
    if !due_date.is_missing() {
        target.due_date = due_date;
    }
    if !end_at.is_missing() {
        target.end_at = end_at;
    }
    if !end_date.is_missing() {
        target.end_date = end_date;
    }
    if !assignee_user_id.is_missing() {
        target.assignee_user_id = assignee_user_id;
    }
    if !quantity.is_missing() {
        target.quantity = quantity;
    }
    if !unit.is_missing() {
        target.unit = unit;
    }
    if tags.is_some() {
        target.tags = tags;
    }
    if subtasks.is_some() {
        target.subtasks = subtasks;
    }
    if !recurrence.is_missing() {
        target.recurrence = recurrence;
    }
    if list_id.is_some() {
        target.list_id = list_id;
    }
}

/// Ответ на кнопку от «Оставить мой» / «Оставить текущий».
async fn resolve_conflict(
    ctx: &mut Ctx<'_>,
    mut editor: Editor,
    item_id: Uuid,
    mut base: ItemSnapshot,
    mine: bool,
) -> Result<(), Fail> {
    let Some(resolved) = editor.conflict.take() else {
        return show(ctx, editor).await;
    };
    let back = editor.back();
    let seen = match editor.conflict_seen.take() {
        Some(seen) => seen,
        None => {
            let household_id = ctx.household()?.id;
            let current = items::get(&mut *ctx.conn, household_id, item_id).await?;
            Box::new(ItemSnapshot::from_item(&current))
        }
    };
    if mine {
        // «Оставить мой» — это база поля из экрана конфликта: элементы,
        // которые другой участник успел изменить, пока экран был открыт,
        // проверяются заново, а уже решённые поля конфликтом не считаются.
        for field in &resolved {
            adopt(&mut base, seen.as_ref(), *field);
        }
    } else {
        let seen_draft = ItemDraft::from_snapshot(seen.as_ref(), ctx.tz);
        for field in &resolved {
            editor.touched.remove(field);
            restore(
                &mut editor.draft,
                &mut editor.list_id,
                seen.as_ref(),
                &seen_draft,
                *field,
            );
        }
    }
    if mine && let EditorTarget::Item { base: stored, .. } = &mut editor.target {
        // Решённые поля остаются в базе и для следующего экрана конфликта.
        **stored = base.clone();
    }
    let timezone = ctx.tz;
    let attempt = {
        let mut backend = DbSaveBackend {
            ctx: &mut *ctx,
            item_id,
        };
        save_with_retry(&mut editor, &base, timezone, &mut backend).await?
    };
    finish_save(ctx, editor, back, attempt).await
}

async fn cancel(ctx: &mut Ctx<'_>, editor: Editor) -> Result<(), Fail> {
    let back = editor.back();
    super::clear(ctx).await?;
    ctx.toast("Отменено");
    ctx.present(back).await
}

async fn conflict_view(ctx: &mut Ctx<'_>, editor: &Editor, item_id: Uuid) -> Result<Ui, Fail> {
    let back = editor.back();
    let (current_draft, list_id) = match editor.conflict_seen.as_deref() {
        Some(seen) => (ItemDraft::from_snapshot(seen, ctx.tz), seen.list_id),
        None => {
            let household_id = ctx.household()?.id;
            let current = items::get(&mut *ctx.conn, household_id, item_id).await?;
            (ItemDraft::from_item(&current, ctx.tz), current.list_id)
        }
    };
    let household_id = ctx.household()?.id;
    let list = lists::get(&mut *ctx.conn, household_id, list_id).await?;
    let parent = parent_crumb_name_or_list(ctx, &back, &list.name).await?;
    let screen = Screen::Editor {
        item_id: Some(item_id),
        back: Box::new(back),
    };
    let mut ui = screen_heading_names(
        &screen,
        "Конфликт при сохранении",
        parent.as_deref(),
        None,
        None,
    );
    if let Some(conflicts) = &editor.conflict {
        for field in conflicts {
            let ours = field_value(ctx, *field, &editor.draft, editor.list_id).await?;
            let theirs = field_value(ctx, *field, &current_draft, list_id).await?;
            ui = ui
                .bold(format!("{}:", field_title(*field)))
                .text(format!("Мой: {ours}"))
                .text(format!("Сейчас: {theirs}"));
        }
    }
    let mut footer = vec![button(ru::BACK_BUTTON, FormAct::Back)];
    if screen.depth() > 2 {
        footer.push(crate::telegram::rich::button(
            ru::MENU_BUTTON,
            Action::Go { to: Screen::Menu },
        ));
    }
    Ok(ui
        .row(vec![
            button("Оставить мой", FormAct::Conflict { mine: true }),
            button("Оставить текущий", FormAct::Conflict { mine: false }),
        ])
        .row(footer))
}

fn field_title(field: EditorField) -> &'static str {
    match field {
        EditorField::Title => "Название",
        EditorField::Due => "Срок",
        EditorField::End => "Конец",
        EditorField::Priority => "Приоритет",
        EditorField::Assignee => "Исполнитель",
        EditorField::Tags => "Теги",
        EditorField::Subtasks => "Подзадачи",
        EditorField::Recurrence => "Повторение",
        EditorField::Notes => "Описание",
        EditorField::List => "Список",
        EditorField::Quantity => "Количество",
        EditorField::Unit => "Единица",
        EditorField::Category => "Отдел",
        EditorField::Reminder => "Напоминания",
    }
}

async fn field_value(
    ctx: &mut Ctx<'_>,
    field: EditorField,
    draft: &ItemDraft,
    list_id: Uuid,
) -> Result<String, Fail> {
    Ok(match field {
        EditorField::Title => draft.title.clone(),
        EditorField::Due => {
            let (due_at, due_date) = draft.due(ctx.tz)?;
            ru::due_label(due_at, due_date, ctx.tz, ctx.now)
                .map_or_else(|| "без срока".to_owned(), |due| ru::capitalize(&due))
        }
        EditorField::End => {
            let (end_at, end_date) = draft.end(ctx.tz)?;
            ru::due_label(end_at, end_date, ctx.tz, ctx.now)
                .map_or_else(|| "без конца".to_owned(), |end| ru::capitalize(&end))
        }
        EditorField::Priority => priority_label(draft.priority).to_owned(),
        EditorField::Assignee => match draft.assignee {
            Some(id) => {
                let household_id = ctx.household()?.id;
                match users::get(&mut *ctx.conn, household_id, id).await {
                    Ok(user) => user.display_name,
                    Err(DomainError::NotFound) => "—".to_owned(),
                    Err(error) => return Err(Fail::Infra(into_sqlx(error))),
                }
            }
            None => "—".to_owned(),
        },
        EditorField::Tags => {
            if draft.tags.is_empty() {
                "нет".to_owned()
            } else {
                draft.tags.join(", ")
            }
        }
        EditorField::Subtasks => {
            if draft.subtasks.is_empty() {
                "нет".to_owned()
            } else {
                draft
                    .subtasks
                    .iter()
                    .map(|subtask| {
                        format!("{} {}", if subtask.done { "☑" } else { "☐" }, subtask.title)
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        EditorField::Recurrence => draft
            .recurrence
            .as_ref()
            .map_or_else(|| "нет".to_owned(), describe_recurrence_draft),
        EditorField::Notes => draft.notes.clone().unwrap_or_else(|| "нет".to_owned()),
        EditorField::List => {
            let household_id = ctx.household()?.id;
            lists::get(&mut *ctx.conn, household_id, list_id)
                .await?
                .name
        }
        EditorField::Quantity => ru::quantity_label(
            draft.quantity.unwrap_or(1.0),
            draft.unit.as_deref().or(Some("шт")),
        ),
        EditorField::Unit => draft.unit.clone().unwrap_or_else(|| "шт".to_owned()),
        EditorField::Category => category_label(ctx, &draft.category_id).await?,
        EditorField::Reminder => reminder_summary(
            draft.reminder_mode,
            &draft.reminder_offsets,
            draft.remind_at,
            ctx.tz,
            ctx.now,
        )
        .unwrap_or_else(|| "по настройкам".to_owned()),
    })
}

async fn category_label(ctx: &mut Ctx<'_>, category_id: &Field<Uuid>) -> Result<String, Fail> {
    match category_id {
        Field::Value(id) => {
            let household_id = ctx.household()?.id;
            match shopping::get_category(&mut *ctx.conn, household_id, *id).await {
                Ok(category) => Ok(clip(&category.name, 40)),
                Err(DomainError::NotFound) => Ok(ru::SHOPPING_NO_CATEGORY.to_owned()),
                Err(error) => Err(Fail::Infra(into_sqlx(error))),
            }
        }
        Field::Null => Ok(ru::SHOPPING_NO_CATEGORY.to_owned()),
        Field::Missing => Ok("авто".to_owned()),
    }
}

/// Обработать текст в открытом поле редактора.
pub(super) async fn on_text(ctx: &mut Ctx<'_>, mut editor: Editor, text: &str) -> Result<(), Fail> {
    let Some(step) = editor.field else {
        ctx.banner(ru::EDITOR_DIRTY);
        return show(ctx, editor).await;
    };
    if !step.expects_text() {
        ctx.banner(ru::EDITOR_DIRTY);
        return show(ctx, editor).await;
    }

    let applied = if step == Step::RemindAtText {
        let settings = NotificationSettings::from_settings(&ctx.user()?.settings);
        let all_day_time = parse_hhmm(&settings.all_day_time, "all_day_time")
            .unwrap_or_else(|_| NaiveTime::from_hms_opt(9, 0, 0).expect("09:00"));
        apply_remind_at_text(&mut editor.draft, text, all_day_time, ctx.tz, ctx.now)
    } else {
        let today = today(ctx);
        let now_time = ctx.now.with_timezone(&ctx.tz).time();
        apply_text(step, &mut editor.draft, text, today, now_time)
    };
    match applied {
        Ok(()) => {
            if let Some(field) = EditorField::from_step(step) {
                editor.touched.insert(field);
            }
            editor.error = None;
            match step {
                // Тег и подзадача добавляются по одному, экран остаётся открыт.
                Step::NewTag => {
                    editor.field = Some(Step::Tags);
                    editor.field_back = None;
                }
                Step::Subtasks => {
                    editor.field = Some(Step::Subtasks);
                    editor.field_back = None;
                }
                // Произвольный интервал и точное время напоминания вводятся с
                // подэкрана поля: после ввода возвращаемся туда, чтобы нажать
                // «Применить».
                Step::Interval | Step::RemindAtText => {
                    if let Some(parent) = editor.field_back.take() {
                        editor.field = Some(parent);
                    } else {
                        editor.field = None;
                        editor.field_backup = None;
                    }
                }
                _ => {
                    editor.field = None;
                    editor.field_back = None;
                    editor.field_backup = None;
                }
            }
        }
        Err(message) => editor.error = Some(message),
    }
    show(ctx, editor).await
}

/// Обработать кнопку редактора.
pub(super) async fn on_action(
    ctx: &mut Ctx<'_>,
    mut editor: Editor,
    act: FormAct,
) -> Result<(), Fail> {
    match act {
        FormAct::Go(step) => {
            if editor.field.is_none() {
                editor.field_backup = Some(editor.draft.clone());
                editor.field_back = None;
            } else {
                // Подэкран поля: «Назад» вернёт на родительский экран, не
                // откатывая уже сделанные там изменения.
                editor.field_back = editor.field;
            }
            if step == Step::Category {
                editor.category_page = 0;
            }
            editor.field = Some(step);
            editor.error = None;
            show(ctx, editor).await
        }
        FormAct::CategoryPage(page) => {
            editor.category_page = page;
            editor.error = None;
            show(ctx, editor).await
        }
        FormAct::Back => {
            // «Назад» из конфликта возвращает в редактор с нашими значениями:
            // выбор ещё не сделан, элемент не менялся.
            if editor.conflict.take().is_some() {
                editor.conflict_seen = None;
                editor.field = None;
                editor.field_back = None;
                editor.error = None;
                return show(ctx, editor).await;
            }
            if let Some(parent) = editor.field_back.take() {
                editor.field = Some(parent);
                editor.error = None;
            } else if let Some(backup) = editor.field_backup.take() {
                editor.draft = backup;
                editor.field = None;
                editor.error = None;
            } else if editor.is_new() && editor.field == Some(Step::Title) {
                // Первое поле создания: «Назад» — это отказ, а не пустой
                // редактор.
                return cancel(ctx, editor).await;
            } else {
                editor.field = None;
                editor.error = None;
            }
            show(ctx, editor).await
        }
        FormAct::Done => {
            if editor.field == Some(Step::Reminder)
                && let Some(message) = reminder_draft_problem(&editor.draft)
            {
                editor.error = Some(message);
                return show(ctx, editor).await;
            }
            if let Some(step) = editor.field
                && let Some(field) = EditorField::from_step(step)
            {
                editor.touched.insert(field);
            }
            editor.field = None;
            editor.field_back = None;
            editor.field_backup = None;
            editor.error = None;
            show(ctx, editor).await
        }
        FormAct::Choose(choice) => {
            let Some(step) = editor.field else {
                return show(ctx, editor).await;
            };
            if step == Step::List {
                if let Choice::List(list_id) = choice {
                    let household_id = ctx.household()?.id;
                    let list = lists::get_visible(&mut *ctx.conn, household_id, list_id).await?;
                    if editor.allows_list_switch() {
                        switch_list(&mut editor, &list);
                    }
                    editor.list_id = list.id;
                    editor.touched.insert(EditorField::List);
                    editor.field = None;
                    editor.field_back = None;
                    editor.field_backup = None;
                    editor.error = None;
                } else {
                    editor.error = Some("Выберите список.".to_owned());
                }
                return show(ctx, editor).await;
            }

            let today = today(ctx);
            match apply_choice(&mut editor.draft, choice, today) {
                Ok(()) => {
                    let multi = matches!(
                        step,
                        Step::Tags
                            | Step::Subtasks
                            | Step::Weekdays
                            | Step::MonthRule
                            | Step::Recurrence
                            | Step::Reminder
                    );
                    if multi {
                        editor.error = None;
                    } else {
                        if let Some(field) = EditorField::from_step(step) {
                            editor.touched.insert(field);
                        }
                        // Выбор на подэкране интервала возвращает на экран
                        // повторения, как и текстовый ввод.
                        if step == Step::Interval {
                            if let Some(parent) = editor.field_back.take() {
                                editor.field = Some(parent);
                            } else {
                                editor.field = None;
                                editor.field_backup = None;
                            }
                        } else {
                            editor.field = None;
                            editor.field_back = None;
                            editor.field_backup = None;
                        }
                        editor.error = None;
                    }
                }
                Err(message) => editor.error = Some(message),
            }
            show(ctx, editor).await
        }
        FormAct::Save => save(ctx, editor, false).await,
        FormAct::SaveAnyway => save(ctx, editor, true).await,
        FormAct::Increase {
            item_id,
            quantity,
            version,
        } => increase_duplicate(ctx, editor, item_id, quantity, version).await,
        FormAct::Cancel => cancel(ctx, editor).await,
        FormAct::Conflict { mine } => {
            let EditorTarget::Item { item_id, base, .. } = &editor.target else {
                return show(ctx, editor).await;
            };
            let item_id = *item_id;
            let base = base.as_ref().clone();
            resolve_conflict(ctx, editor, item_id, base, mine).await
        }
    }
}

/// Переключение списка при создании или правке пункта черновика сбрасывает
/// поля другого типа.
fn switch_list(editor: &mut Editor, list: &crate::domain::models::List) {
    let old_kind = match &editor.target {
        EditorTarget::New { kind, .. } | EditorTarget::DraftItem { kind, .. } => *kind,
        EditorTarget::Item { .. } => return,
    };
    let was_shopping = !matches!(old_kind, ListKind::Tasks | ListKind::Events);
    let shopping = !matches!(list.kind, ListKind::Tasks | ListKind::Events);
    if was_shopping != shopping {
        if shopping {
            editor.draft.date = None;
            editor.draft.time = None;
            editor.draft.priority = crate::domain::models::ItemPriority::Normal;
            editor.draft.tags.clear();
            editor.draft.subtasks.clear();
            editor.draft.recurrence = None;
            editor.draft.reminder_mode = ItemReminderMode::Default;
            editor.draft.reminder_offsets.clear();
            editor.draft.remind_at = None;
            for field in [
                EditorField::Due,
                EditorField::Priority,
                EditorField::Tags,
                EditorField::Subtasks,
                EditorField::Recurrence,
                EditorField::Reminder,
            ] {
                editor.touched.remove(&field);
            }
            if matches!(editor.field, Some(Step::Reminder | Step::RemindAtText)) {
                editor.field = None;
            }
        } else {
            editor.draft.quantity = None;
            editor.draft.unit = None;
            editor.touched.remove(&EditorField::Quantity);
            editor.touched.remove(&EditorField::Unit);
        }
    }
    if old_kind == ListKind::Shopping && list.kind != ListKind::Shopping {
        editor.draft.category_id = Field::Missing;
        editor.category_page = 0;
        editor.touched.remove(&EditorField::Category);
        if editor.field == Some(Step::Category) {
            editor.field = None;
        }
    }
    match &mut editor.target {
        EditorTarget::New { kind, .. } | EditorTarget::DraftItem { kind, .. } => *kind = list.kind,
        EditorTarget::Item { .. } => {}
    }
    editor.duplicate = None;
}

/// Увеличить количество найденного дубликата и вернуться в список.
async fn increase_duplicate(
    ctx: &mut Ctx<'_>,
    editor: Editor,
    item_id: Uuid,
    quantity: f64,
    version: i32,
) -> Result<(), Fail> {
    let household = ctx.household()?.clone();
    let actor = ctx.actor()?;
    let patch = ItemPatch {
        quantity: Field::Value(quantity),
        ..ItemPatch::default()
    };
    items::update(
        &mut *ctx.conn,
        household.id,
        &actor,
        item_id,
        version,
        patch,
        &household.timezone,
        ctx.now,
    )
    .await?;
    let back = editor.back();
    let list_id = editor.list_id;
    super::clear(ctx).await?;
    ctx.toast("Количество увеличено");
    ctx.present(created_screen(&back, list_id)).await
}

#[cfg(test)]
mod tests {
    use chrono::{NaiveDate, NaiveTime};

    use crate::domain::models::{ItemPriority, ItemSource, ItemStatus};

    use super::*;
    use crate::telegram::bot::model::SubtaskDraft;

    fn snapshot() -> ItemSnapshot {
        ItemSnapshot {
            list_id: Uuid::nil(),
            title: "Старое".into(),
            notes: None,
            due_at: None,
            due_date: None,
            end_at: None,
            end_date: None,
            priority: ItemPriority::Normal,
            assignee: None,
            tags: vec!["дом".into()],
            subtasks: vec![SubtaskDraft {
                title: "Позвонить".into(),
                done: false,
            }],
            recurrence: None,
            quantity: None,
            unit: None,
            category_id: None,
            reminder_mode: ItemReminderMode::Default,
            reminder_offsets: None,
            remind_at: None,
        }
    }

    fn draft() -> ItemDraft {
        ItemDraft {
            title: "Старое".into(),
            tags: vec!["дом".into()],
            subtasks: vec![SubtaskDraft {
                title: "Позвонить".into(),
                done: false,
            }],
            ..ItemDraft::default()
        }
    }

    fn editor_with(draft: ItemDraft, base: &ItemSnapshot, touched: &[EditorField]) -> Editor {
        Editor {
            target: EditorTarget::Item {
                item_id: Uuid::nil(),
                base: Box::new(base.clone()),
                back: Screen::Menu,
            },
            draft,
            touched: touched.iter().copied().collect(),
            field: None,
            field_back: None,
            field_backup: None,
            list_id: base.list_id,
            error: None,
            conflict: None,
            conflict_seen: None,
            duplicate: None,
            category_page: 0,
        }
    }

    #[test]
    fn touched_value_equal_to_the_snapshot_is_not_a_change() {
        let base = snapshot();
        let draft = draft();
        assert!(
            value_eq(
                EditorField::Title,
                &draft,
                base.list_id,
                &base,
                chrono_tz::UTC
            )
            .expect("title")
        );
        assert!(
            value_eq(
                EditorField::Tags,
                &draft,
                base.list_id,
                &base,
                chrono_tz::UTC
            )
            .expect("tags")
        );
        assert!(
            value_eq(
                EditorField::Subtasks,
                &draft,
                base.list_id,
                &base,
                chrono_tz::UTC
            )
            .expect("subtasks")
        );
    }

    #[test]
    fn recurrence_is_compared_without_the_occurrence_slot() {
        let mut base_rule = Recurrence {
            freq: RecurrenceFreq::Weekly,
            interval: 1,
            byweekday: vec![2, 5],
            until: None,
            timezone: "Europe/Moscow".into(),
            anchor_date: NaiveDate::from_ymd_opt(2026, 11, 3).expect("date"),
            month_rule: None,
            occurrence_date: None,
            occurrence_time: None,
        };
        let mut current = base_rule.clone();
        current.occurrence_date = NaiveDate::from_ymd_opt(2026, 11, 4);
        current.occurrence_time = NaiveTime::from_hms_opt(9, 0, 0);
        assert!(current.same_rule(&base_rule));

        base_rule.interval = 2;
        assert!(!current.same_rule(&base_rule));
    }

    #[test]
    fn draft_rule_ignores_the_slot_and_anchor() {
        let rule = Recurrence {
            freq: RecurrenceFreq::Weekly,
            interval: 2,
            byweekday: vec![2, 5],
            until: None,
            timezone: "Europe/Moscow".into(),
            anchor_date: NaiveDate::from_ymd_opt(2026, 11, 3).expect("date"),
            month_rule: None,
            occurrence_date: Some(NaiveDate::from_ymd_opt(2026, 11, 5).expect("date")),
            occurrence_time: NaiveTime::from_hms_opt(9, 0, 0),
        };
        let draft = RecurrenceDraft {
            freq: RecurrenceFreq::Weekly,
            interval: 2,
            weekdays: vec![2, 5],
            month_rule: None,
        };
        assert!(draft_rule_eq(Some(&draft), Some(&rule)));
        assert!(!draft_rule_eq(None, Some(&rule)));
    }

    fn item(title: &str, notes: Option<&str>) -> Item {
        Item {
            id: Uuid::nil(),
            household_id: Uuid::nil(),
            list_id: Uuid::nil(),
            title: title.into(),
            notes: notes.map(str::to_owned),
            status: ItemStatus::Open,
            priority: ItemPriority::Normal,
            due_at: None,
            due_date: None,
            end_at: None,
            end_date: None,
            assignee_user_id: None,
            created_by_user_id: None,
            source: ItemSource::Telegram,
            capture_id: None,
            completed_at: None,
            completed_by_user_id: None,
            quantity: None,
            unit: None,
            category_id: None,
            position: 0,
            version: 1,
            recurrence: None,
            reminder_mode: crate::domain::models::ItemReminderMode::Default,
            reminder_offsets: None,
            remind_at: None,
            created_at: chrono::DateTime::UNIX_EPOCH,
            updated_at: chrono::DateTime::UNIX_EPOCH,
            deleted_at: None,
            tags: Vec::new(),
            subtasks: Vec::new(),
        }
    }

    #[derive(Default)]
    struct FakeBackend {
        items: std::collections::VecDeque<Item>,
        outcomes: std::collections::VecDeque<WriteOutcome>,
        loads: usize,
        write_titles: Vec<String>,
    }

    impl FakeBackend {
        fn new(items: Vec<Item>, outcomes: Vec<WriteOutcome>) -> Self {
            Self {
                items: items.into(),
                outcomes: outcomes.into(),
                ..Self::default()
            }
        }
    }

    impl SaveBackend for FakeBackend {
        async fn load(&mut self) -> Result<Item, Fail> {
            self.loads += 1;
            Ok(self.items.pop_front().expect("fake load"))
        }

        async fn write(
            &mut self,
            _editor: &Editor,
            _changed: &BTreeSet<EditorField>,
            current: &Item,
        ) -> Result<WriteOutcome, Fail> {
            self.write_titles.push(current.title.clone());
            Ok(self.outcomes.pop_front().expect("fake write outcome"))
        }
    }

    #[tokio::test]
    async fn a_write_conflict_is_retried_and_then_saved() {
        let base = snapshot();
        let mut draft = draft();
        draft.title = "Новое".into();
        let mut editor = editor_with(draft, &base, &[EditorField::Title]);
        // Другой участник изменил нетронутое поле: повтор читает свежий
        // элемент и записывает по новой версии.
        let mut backend = FakeBackend::new(
            vec![item("Старое", None), item("Старое", Some("чужая заметка"))],
            vec![WriteOutcome::Conflict, WriteOutcome::Saved],
        );

        let attempt = save_with_retry(&mut editor, &base, chrono_tz::UTC, &mut backend)
            .await
            .expect("save");

        assert!(matches!(attempt, SaveAttempt::Saved));
        assert_eq!(backend.loads, 2, "the conflict rereads the element");
        assert_eq!(
            backend.write_titles,
            ["Старое", "Старое"],
            "the second write uses the freshly read element"
        );
        assert!(editor.conflict.is_none());
    }

    #[tokio::test]
    async fn a_second_write_conflict_shows_only_real_fields() {
        let base = snapshot();
        let mut draft = draft();
        draft.title = "Новое".into();
        let mut editor = editor_with(draft, &base, &[EditorField::Title]);
        let mut backend = FakeBackend::new(
            vec![
                item("Старое", None),
                // Между чтением и записью изменили нетронутую заметку.
                item("Старое", Some("чужая заметка")),
                // После второго конфликта свежий снимок: тот же срок/название
                // уже изменён другим участником.
                item("Чужое", Some("чужая заметка")),
            ],
            vec![WriteOutcome::Conflict, WriteOutcome::Conflict],
        );

        let attempt = save_with_retry(&mut editor, &base, chrono_tz::UTC, &mut backend)
            .await
            .expect("save");

        assert!(matches!(attempt, SaveAttempt::Conflict));
        assert_eq!(backend.loads, 3, "the second conflict rereads the element");
        assert_eq!(
            editor.conflict,
            Some(BTreeSet::from([EditorField::Title])),
            "only the field that really differs is shown"
        );
        assert_eq!(editor.draft.title, "Новое", "the draft is not cleared");
        let seen = editor.conflict_seen.as_deref().expect("seen snapshot");
        assert_eq!(seen.title, "Чужое", "the screen uses the fresh snapshot");
    }

    #[tokio::test]
    async fn a_conflict_on_an_untouched_field_retries_instead_of_a_blank_screen() {
        let base = snapshot();
        let mut draft = draft();
        draft.title = "Новое".into();
        let mut editor = editor_with(draft, &base, &[EditorField::Title]);
        let mut backend = FakeBackend::new(
            vec![
                item("Старое", None),
                item("Старое", Some("первая заметка")),
                item("Старое", Some("вторая заметка")),
                item("Старое", Some("третья заметка")),
            ],
            vec![
                WriteOutcome::Conflict,
                WriteOutcome::Conflict,
                WriteOutcome::Saved,
            ],
        );

        let attempt = save_with_retry(&mut editor, &base, chrono_tz::UTC, &mut backend)
            .await
            .expect("save");

        assert!(matches!(attempt, SaveAttempt::Saved));
        assert!(editor.conflict.is_none(), "no blank conflict screen");
        assert_eq!(backend.write_titles.len(), 3, "the write is repeated");
    }

    #[test]
    fn keeping_the_current_due_restores_it_in_the_draft() {
        let base = snapshot();
        let mut draft = draft();
        draft.date = Some(NaiveDate::from_ymd_opt(2026, 11, 19).expect("date"));
        let mut editor = editor_with(draft, &base, &[EditorField::Due]);
        let mut seen = base.clone();
        seen.due_date = Some(NaiveDate::from_ymd_opt(2026, 11, 20).expect("date"));
        let seen_draft = ItemDraft::from_snapshot(&seen, chrono_tz::UTC);

        editor.touched.remove(&EditorField::Due);
        restore(
            &mut editor.draft,
            &mut editor.list_id,
            &seen,
            &seen_draft,
            EditorField::Due,
        );

        assert_eq!(
            editor.draft.date,
            Some(NaiveDate::from_ymd_opt(2026, 11, 20).expect("date"))
        );
        assert_eq!(editor.draft.time, None);
    }

    #[test]
    fn quantity_field_is_part_of_the_shopping_snapshot() {
        let base = snapshot();
        let mut draft = draft();
        draft.quantity = Some(2.0);
        assert!(
            !value_eq(
                EditorField::Quantity,
                &draft,
                base.list_id,
                &base,
                chrono_tz::UTC
            )
            .expect("quantity")
        );
    }

    #[test]
    fn switch_list_from_shopping_to_checklist_clears_category_state() {
        let cat_id = Uuid::now_v7();
        let checklist = crate::domain::models::List {
            id: Uuid::now_v7(),
            household_id: Uuid::nil(),
            name: "Чек-лист".into(),
            kind: ListKind::Checklist,
            is_default: false,
            is_archived: false,
            position: 1,
            created_at: chrono::DateTime::UNIX_EPOCH,
            updated_at: chrono::DateTime::UNIX_EPOCH,
            deleted_at: None,
        };
        let mut editor = Editor {
            target: EditorTarget::New {
                kind: ListKind::Shopping,
                back: Screen::Menu,
            },
            draft: ItemDraft {
                title: "Молоко".into(),
                quantity: Some(2.0),
                unit: Some("л".into()),
                category_id: Field::Value(cat_id),
                ..ItemDraft::default()
            },
            touched: BTreeSet::from([EditorField::Category, EditorField::Quantity]),
            field: Some(Step::Category),
            field_back: None,
            field_backup: None,
            list_id: Uuid::nil(),
            error: None,
            conflict: None,
            conflict_seen: None,
            duplicate: None,
            category_page: 2,
        };

        switch_list(&mut editor, &checklist);

        assert_eq!(editor.draft.category_id, Field::Missing);
        assert_eq!(editor.category_page, 0);
        assert!(!editor.touched.contains(&EditorField::Category));
        assert_eq!(editor.field, None);
        // Quantity/unit are still valid for Checklist and must stay intact.
        assert_eq!(editor.draft.quantity, Some(2.0));
        assert!(editor.touched.contains(&EditorField::Quantity));
        assert!(matches!(
            editor.target,
            EditorTarget::New {
                kind: ListKind::Checklist,
                ..
            }
        ));
    }

    #[test]
    fn category_participates_in_merge_and_conflict_resolution() {
        let cat_a = Uuid::now_v7();
        let cat_b = Uuid::now_v7();
        let cat_c = Uuid::now_v7();

        // 1. merge() forwards non-missing category_id and preserves target when source is Missing.
        let mut target = ItemPatch::default();
        merge(
            &mut target,
            ItemPatch {
                category_id: Field::Value(cat_b),
                ..ItemPatch::default()
            },
        );
        assert_eq!(target.category_id, Field::Value(cat_b));
        merge(&mut target, ItemPatch::default());
        assert_eq!(target.category_id, Field::Value(cat_b));
        merge(
            &mut target,
            ItemPatch {
                category_id: Field::Null,
                ..ItemPatch::default()
            },
        );
        assert_eq!(target.category_id, Field::Null);

        // 2. conflicts() detects concurrent category change; restore() and adopt() update it.
        let mut base = snapshot();
        base.category_id = Some(cat_a);
        let mut current = base.clone();
        current.category_id = Some(cat_c);
        let mut ours = draft();
        ours.category_id = Field::Value(cat_b);
        let mut editor = editor_with(ours, &base, &[EditorField::Category]);

        let changed = changed_fields(&editor, &base, chrono_tz::UTC).expect("changed");
        assert!(changed.contains(&EditorField::Category));
        let found =
            conflicts(&editor, &current, &base, &changed, chrono_tz::UTC).expect("conflicts");
        assert_eq!(found, BTreeSet::from([EditorField::Category]));

        // Keeping current restores cat_c into the draft.
        let current_draft = ItemDraft::from_snapshot(&current, chrono_tz::UTC);
        restore(
            &mut editor.draft,
            &mut editor.list_id,
            &current,
            &current_draft,
            EditorField::Category,
        );
        assert_eq!(editor.draft.category_id, Field::Value(cat_c));

        // Adopting current updates base.category_id.
        adopt(&mut base, &current, EditorField::Category);
        assert_eq!(base.category_id, Some(cat_c));
    }

    #[test]
    fn switch_list_from_tasks_or_events_to_shopping_or_checklist_clears_reminders() {
        let remind_at = chrono::DateTime::parse_from_rfc3339("2026-11-15T12:00:00Z")
            .expect("dt")
            .with_timezone(&chrono::Utc);
        for from_kind in [ListKind::Tasks, ListKind::Events] {
            for to_kind in [ListKind::Shopping, ListKind::Checklist] {
                let target_list = crate::domain::models::List {
                    id: Uuid::now_v7(),
                    household_id: Uuid::nil(),
                    name: "Покупки".into(),
                    kind: to_kind,
                    is_default: false,
                    is_archived: false,
                    position: 1,
                    created_at: chrono::DateTime::UNIX_EPOCH,
                    updated_at: chrono::DateTime::UNIX_EPOCH,
                    deleted_at: None,
                };
                let mut editor = Editor {
                    target: EditorTarget::New {
                        kind: from_kind,
                        back: Screen::Menu,
                    },
                    draft: ItemDraft {
                        title: "Молоко".into(),
                        reminder_mode: ItemReminderMode::Custom,
                        reminder_offsets: vec![60, 15],
                        remind_at: Some(remind_at),
                        ..ItemDraft::default()
                    },
                    touched: BTreeSet::from([EditorField::Reminder, EditorField::Title]),
                    field: Some(Step::Reminder),
                    field_back: None,
                    field_backup: None,
                    list_id: Uuid::nil(),
                    error: None,
                    conflict: None,
                    conflict_seen: None,
                    duplicate: None,
                    category_page: 0,
                };

                switch_list(&mut editor, &target_list);

                assert_eq!(editor.draft.reminder_mode, ItemReminderMode::Default);
                assert!(editor.draft.reminder_offsets.is_empty());
                assert_eq!(editor.draft.remind_at, None);
                assert!(!editor.touched.contains(&EditorField::Reminder));
                assert!(editor.touched.contains(&EditorField::Title));
                assert_eq!(editor.field, None);
            }
        }
    }

    #[test]
    fn reminder_participates_in_merge_and_conflict_resolution() {
        let at_a = chrono::DateTime::parse_from_rfc3339("2026-11-15T10:00:00Z")
            .expect("dt")
            .with_timezone(&chrono::Utc);
        let at_b = chrono::DateTime::parse_from_rfc3339("2026-11-15T12:00:00Z")
            .expect("dt")
            .with_timezone(&chrono::Utc);
        let at_c = chrono::DateTime::parse_from_rfc3339("2026-11-15T14:00:00Z")
            .expect("dt")
            .with_timezone(&chrono::Utc);

        // 1. merge() forwards non-missing reminder fields and preserves target when Missing.
        let mut target = ItemPatch::default();
        merge(
            &mut target,
            ItemPatch {
                reminder_mode: Field::Value(ItemReminderMode::Custom),
                reminder_offsets: Field::Value(vec![60, 15]),
                remind_at: Field::Value(at_b),
                ..ItemPatch::default()
            },
        );
        assert_eq!(target.reminder_mode, Field::Value(ItemReminderMode::Custom));
        assert_eq!(target.reminder_offsets, Field::Value(vec![60, 15]));
        assert_eq!(target.remind_at, Field::Value(at_b));

        merge(&mut target, ItemPatch::default());
        assert_eq!(target.reminder_mode, Field::Value(ItemReminderMode::Custom));
        assert_eq!(target.reminder_offsets, Field::Value(vec![60, 15]));
        assert_eq!(target.remind_at, Field::Value(at_b));

        merge(
            &mut target,
            ItemPatch {
                reminder_mode: Field::Value(ItemReminderMode::Default),
                remind_at: Field::Null,
                ..ItemPatch::default()
            },
        );
        assert_eq!(
            target.reminder_mode,
            Field::Value(ItemReminderMode::Default)
        );
        assert_eq!(target.remind_at, Field::Null);

        // 2. conflicts() detects concurrent reminder change; restore() and adopt() update all 3 fields.
        let mut base = snapshot();
        base.reminder_mode = ItemReminderMode::Custom;
        base.reminder_offsets = Some(vec![60]);
        base.remind_at = Some(at_a);

        let mut current = base.clone();
        current.reminder_mode = ItemReminderMode::Custom;
        current.reminder_offsets = Some(vec![1440, 30]);
        current.remind_at = Some(at_c);

        let mut ours = draft();
        ours.reminder_mode = ItemReminderMode::Custom;
        ours.reminder_offsets = vec![60, 15];
        ours.remind_at = Some(at_b);

        let mut editor = editor_with(ours, &base, &[EditorField::Reminder]);
        let changed = changed_fields(&editor, &base, chrono_tz::UTC).expect("changed");
        assert!(changed.contains(&EditorField::Reminder));
        let found =
            conflicts(&editor, &current, &base, &changed, chrono_tz::UTC).expect("conflicts");
        assert_eq!(found, BTreeSet::from([EditorField::Reminder]));

        let current_draft = ItemDraft::from_snapshot(&current, chrono_tz::UTC);
        restore(
            &mut editor.draft,
            &mut editor.list_id,
            &current,
            &current_draft,
            EditorField::Reminder,
        );
        assert_eq!(editor.draft.reminder_mode, ItemReminderMode::Custom);
        assert_eq!(editor.draft.reminder_offsets, vec![1440, 30]);
        assert_eq!(editor.draft.remind_at, Some(at_c));

        adopt(&mut base, &current, EditorField::Reminder);
        assert_eq!(base.reminder_mode, ItemReminderMode::Custom);
        assert_eq!(base.reminder_offsets, Some(vec![1440, 30]));
        assert_eq!(base.remind_at, Some(at_c));
    }
}
