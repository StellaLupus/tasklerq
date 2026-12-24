//! Экраны «📌 Виды» и конструктор расширенных фильтров.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::models::{ItemPriority, ItemStatus, List, ListKind};
use crate::domain::search::{
    AssigneeFilter, BuiltInPreset, DuePreset, FilterSpec, MAX_QUERY, SavedViewScope, SearchSort,
    StatusQuery,
};
use crate::domain::validation::MAX_TAGS;
use crate::storage::repositories::items::SearchHit;
use crate::storage::repositories::{items, lists, saved_views, tags, users};
use crate::telegram::rich::{Button, button};
use crate::telegram::ru;
use crate::telegram::views::{self as view_store, Lookup};

use super::card::priority_label;
use super::model::{
    Action, BulkSource, FilterAct, FilterBuilder, FilterStep, Form, PAGE_SIZE, Screen,
    StatusFilter, Ui, screen_heading,
};
use super::screens::{clip, nav_row, page_bounds, pager};
use super::{Ctx, Fail};

fn go(label: &str, to: Screen) -> Button<Action> {
    button(label, Action::Go { to })
}

fn filter_btn(label: impl Into<String>, act: FilterAct) -> Button<Action> {
    button(label, Action::Filter { act })
}

pub(super) fn format_hit_label(hit: &SearchHit, tz: Tz, now: DateTime<Utc>) -> String {
    if hit.list_kind == ListKind::Events {
        return format!(
            "{} · {}",
            clip(&hit.item.title, 34),
            clip(&hit.list_name, 14)
        );
    }
    let mark = if hit.item.status == ItemStatus::Done {
        "✅ "
    } else {
        ""
    };
    let mut label = format!(
        "{mark}{} · {}",
        clip(&hit.item.title, 34),
        clip(&hit.list_name, 14)
    );
    if hit.item.status == ItemStatus::Done {
        label.push_str(" · выполнено");
    } else if hit.list_kind != ListKind::Tasks {
        if let Some(quantity) = hit.item.quantity {
            label.push_str(&format!(
                " · {}",
                ru::quantity_label(quantity, hit.item.unit.as_deref())
            ));
        }
    } else if let Some(due) = ru::due_label(hit.item.due_at, hit.item.due_date, tz, now) {
        label.push_str(&format!(" · {due}"));
    }
    label
}

// ---------------------------------------------------------------------
// Экраны видов
// ---------------------------------------------------------------------

/// Экран «📌 Виды».
pub async fn index(ctx: &mut Ctx<'_>, page: u32) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let user_id = ctx.user()?.id;
    let saved = saved_views::list_for_user(&mut *ctx.conn, household_id, user_id).await?;

    let (start, end, page_idx, pages) = page_bounds(saved.len(), page);
    let here = |p: usize| Screen::Views {
        page: u32::try_from(p).unwrap_or(0),
    };
    let screen = here(page_idx);
    let mut ui = Ui::new().heading(screen.trail("Виды", None));

    if page_idx == 0 {
        ui = ui
            .row(vec![
                go(
                    ru::preset_button_label(BuiltInPreset::Overdue),
                    Screen::BuiltInView {
                        preset: BuiltInPreset::Overdue,
                        page: 0,
                    },
                ),
                go(
                    ru::preset_button_label(BuiltInPreset::UrgentHigh),
                    Screen::BuiltInView {
                        preset: BuiltInPreset::UrgentHigh,
                        page: 0,
                    },
                ),
            ])
            .row(vec![
                go(
                    ru::preset_button_label(BuiltInPreset::Unassigned),
                    Screen::BuiltInView {
                        preset: BuiltInPreset::Unassigned,
                        page: 0,
                    },
                ),
                go(
                    ru::preset_button_label(BuiltInPreset::NoDue),
                    Screen::BuiltInView {
                        preset: BuiltInPreset::NoDue,
                        page: 0,
                    },
                ),
            ]);
    }

    if saved.is_empty() {
        ui = ui.text("Сохранённых видов пока нет.");
    } else {
        let mut current_scope: Option<SavedViewScope> = None;
        for view in &saved[start..end] {
            if current_scope != Some(view.scope) {
                let title = match view.scope {
                    SavedViewScope::Household => "Семейные",
                    SavedViewScope::Personal => "Мои",
                };
                ui = ui.bold(title);
                current_scope = Some(view.scope);
            }
            let icon = match view.scope {
                SavedViewScope::Household => "🏠",
                SavedViewScope::Personal => "👤",
            };
            ui = ui.row(vec![go(
                &format!("{icon} {}", clip(&view.name, 36)),
                Screen::SavedView {
                    view_id: view.id,
                    page: 0,
                },
            )]);
        }
    }

    let ui = pager(ui, page_idx, pages, here);
    Ok(ui
        .row(vec![
            button(
                "➕ Новый вид",
                Action::FilterOpen {
                    filter: Box::new(FilterSpec::default()),
                    back: screen.clone(),
                    editing_view_id: None,
                    start_save: false,
                },
            ),
            button("🔎 Поиск", Action::SearchStart),
        ])
        .row(nav_row(&screen, Screen::Menu)))
}

/// Экран встроенного пресета.
pub async fn built_in(ctx: &mut Ctx<'_>, preset: BuiltInPreset, page: u32) -> Result<Ui, Fail> {
    let household = ctx.household()?.clone();
    let user_id = ctx.user()?.id;
    let spec = preset.filter_spec();
    let page_size = u32::try_from(PAGE_SIZE).unwrap_or(8);
    let filtered = items::list_filtered_page(
        &mut *ctx.conn,
        household.id,
        ctx.tz.name(),
        &household.timezone,
        ctx.now,
        &spec,
        Some(user_id),
        page,
        page_size,
    )
    .await?;

    let current_page = usize::try_from(filtered.page).unwrap_or(0);
    let here = |p: usize| Screen::BuiltInView {
        preset,
        page: u32::try_from(p).unwrap_or(0),
    };
    let current = here(current_page);
    let mut ui = Ui::new().heading(current.trail(ru::preset_short_name(preset), None));

    if filtered.hits.is_empty() {
        ui = ui.text("Ничего не нашлось");
    } else {
        ui = ui.text(format!("Найдено {}", ru::results(filtered.total)));
        for hit in &filtered.hits {
            ui = ui.row(vec![go(
                &format_hit_label(hit, ctx.tz, ctx.now),
                Screen::Item {
                    item_id: hit.item.id,
                    back: Box::new(current.clone()),
                    completion_id: None,
                },
            )]);
        }
        let total_usize = usize::try_from(filtered.total).unwrap_or(0);
        let pages = total_usize.div_ceil(PAGE_SIZE).max(1);
        ui = pager(ui, current_page, pages, here);
    }

    let mut actions = Vec::new();
    if !filtered.hits.is_empty() {
        actions.push(button(
            ru::BULK_SELECT_BUTTON,
            Action::BulkStart {
                source: BulkSource::BuiltIn(preset),
                back: current.clone(),
            },
        ));
    }
    actions.push(button(
        "🎛 Фильтры",
        Action::FilterOpen {
            filter: Box::new(spec),
            back: current.clone(),
            editing_view_id: None,
            start_save: false,
        },
    ));
    Ok(ui
        .row(actions)
        .row(nav_row(&current, Screen::Views { page: 0 })))
}

/// Экран сохранённого вида.
pub async fn saved(ctx: &mut Ctx<'_>, view_id: Uuid, page: u32) -> Result<Ui, Fail> {
    let household = ctx.household()?.clone();
    let user_id = ctx.user()?.id;
    let view = match saved_views::get_visible(&mut *ctx.conn, household.id, view_id, Some(user_id))
        .await
    {
        Ok(view) => view,
        Err(DomainError::NotFound) => {
            let screen = Screen::SavedView { view_id, page: 0 };
            return Ok(Ui::new()
                .heading(screen.trail("Вид не найден", None))
                .text("Этот вид был удалён или больше недоступен.")
                .row(nav_row(&screen, Screen::Views { page: 0 })));
        }
        Err(error) => return Err(error.into()),
    };

    let stale =
        saved_views::describe_stale_refs(&mut *ctx.conn, household.id, &view.filter).await?;
    let page_size = u32::try_from(PAGE_SIZE).unwrap_or(8);
    let filtered = items::list_filtered_page(
        &mut *ctx.conn,
        household.id,
        ctx.tz.name(),
        &household.timezone,
        ctx.now,
        &view.filter,
        Some(user_id),
        page,
        page_size,
    )
    .await?;

    let current_page = usize::try_from(filtered.page).unwrap_or(0);
    let here = |p: usize| Screen::SavedView {
        view_id,
        page: u32::try_from(p).unwrap_or(0),
    };
    let current = here(current_page);
    let mut ui = Ui::new().heading(current.trail(&view.name, None));
    if let Some(notice) = ru::stale_view_refs_notice(stale) {
        ui = ui.text(notice);
    }

    if filtered.hits.is_empty() {
        ui = ui.text("Ничего не нашлось");
    } else {
        ui = ui.text(format!("Найдено {}", ru::results(filtered.total)));
        for hit in &filtered.hits {
            ui = ui.row(vec![go(
                &format_hit_label(hit, ctx.tz, ctx.now),
                Screen::Item {
                    item_id: hit.item.id,
                    back: Box::new(current.clone()),
                    completion_id: None,
                },
            )]);
        }
        let total_usize = usize::try_from(filtered.total).unwrap_or(0);
        let pages = total_usize.div_ceil(PAGE_SIZE).max(1);
        ui = pager(ui, current_page, pages, here);
    }

    if !filtered.hits.is_empty() {
        ui = ui.row(vec![button(
            ru::BULK_SELECT_BUTTON,
            Action::BulkStart {
                source: BulkSource::SavedView(view.id),
                back: current.clone(),
            },
        )]);
    }

    Ok(ui
        .row(vec![
            button(
                "🎛 Изменить",
                Action::FilterOpen {
                    filter: Box::new(view.filter.clone()),
                    back: current.clone(),
                    editing_view_id: Some(view.id),
                    start_save: false,
                },
            ),
            go("🗑 Удалить", Screen::ConfirmDeleteView { view_id: view.id }),
        ])
        .row(nav_row(&current, Screen::Views { page: 0 })))
}

/// Экран подтверждения удаления сохранённого вида.
pub async fn confirm_delete(ctx: &mut Ctx<'_>, view_id: Uuid) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let user_id = ctx.user()?.id;
    let view = match saved_views::get_visible(&mut *ctx.conn, household_id, view_id, Some(user_id))
        .await
    {
        Ok(view) => view,
        Err(DomainError::NotFound) => return index(ctx, 0).await,
        Err(error) => return Err(error.into()),
    };

    let screen = Screen::ConfirmDeleteView { view_id };
    let title = format!("Удалить «{}»?", view.name);
    let scope_note = match view.scope {
        SavedViewScope::Household => "Семейный вид будет удалён для всех участников.",
        SavedViewScope::Personal => "Личный вид будет удалён.",
    };
    Ok(screen_heading(&screen, &title, Some(&view.name))
        .text(scope_note)
        .row(vec![button(
            "🗑 Да, удалить",
            Action::ViewDeleteDo { view_id },
        )])
        .row(nav_row(&screen, Screen::SavedView { view_id, page: 0 })))
}

/// Подтверждённое удаление сохранённого вида.
pub async fn delete_do(ctx: &mut Ctx<'_>, view_id: Uuid) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let user_id = ctx.user()?.id;
    match saved_views::delete(&mut *ctx.conn, household_id, view_id, Some(user_id)).await {
        Ok(()) => ctx.toast("Вид удалён"),
        Err(DomainError::NotFound) => ctx.toast("Вид уже удалён"),
        Err(error) => return Err(error.into()),
    }
    ctx.present(Screen::Views { page: 0 }).await
}

// ---------------------------------------------------------------------
// Конструктор фильтров (Form::FilterBuilder)
// ---------------------------------------------------------------------

async fn put_builder(ctx: &mut Ctx<'_>, builder: &FilterBuilder) -> Result<(), Fail> {
    let form = Form::FilterBuilder(Box::new(builder.clone()));
    let data = super::to_json(&form)?;
    view_store::put_conversation(
        &mut *ctx.conn,
        ctx.chat_id,
        ctx.sender.id,
        form.kind_name(),
        &data,
        ctx.now,
    )
    .await?;
    Ok(())
}

async fn clear_builder(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    view_store::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
    Ok(())
}

async fn load_builder(ctx: &mut Ctx<'_>) -> Result<Option<FilterBuilder>, Fail> {
    match view_store::conversation(&mut *ctx.conn, ctx.chat_id, ctx.now).await? {
        Lookup::Active(conversation) if conversation.telegram_user_id == ctx.sender.id => {
            match super::forms::parse(conversation.data) {
                Some(Form::FilterBuilder(builder)) => Ok(Some(*builder)),
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

/// Открыть конструктор фильтров.
pub async fn open_filter(
    ctx: &mut Ctx<'_>,
    filter: FilterSpec,
    back: Screen,
    editing_view_id: Option<Uuid>,
    start_save: bool,
) -> Result<(), Fail> {
    ctx.user()?;
    let step = if start_save {
        if editing_view_id.is_some() {
            FilterStep::SaveName
        } else {
            FilterStep::SaveScope
        }
    } else {
        FilterStep::Hub
    };
    let builder = FilterBuilder {
        spec: filter,
        step,
        back,
        editing_view_id,
        save_scope: None,
        tags_page: 0,
        lists_page: 0,
        error: None,
        filter_dirty: false,
    };
    put_builder(ctx, &builder).await?;
    ctx.present(Screen::Form).await
}

/// Отрисовка формы `Form::FilterBuilder`.
pub async fn builder_view(ctx: &mut Ctx<'_>, builder: &FilterBuilder) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let mut ui = match builder.step {
        FilterStep::Hub => {
            let heading = if builder.editing_view_id.is_some() {
                "Изменить вид"
            } else {
                "Фильтры"
            };
            let mut ui = Ui::new().heading(heading);
            if let Some(error) = &builder.error {
                ui = ui.text(format!("⚠️ {error}"));
            }

            let all_lists = lists::list(&mut *ctx.conn, household_id).await?;
            let list_names: HashMap<Uuid, String> = all_lists
                .into_iter()
                .filter(|list| !list.is_archived)
                .map(|list| (list.id, list.name))
                .collect();
            let member_names: HashMap<Uuid, String> =
                users::list_active(&mut *ctx.conn, household_id)
                    .await?
                    .into_iter()
                    .map(|user| (user.id, user.display_name))
                    .collect();

            ui = ui.text(filter_summary(
                &builder.spec,
                &list_names,
                &member_names,
                ctx.tz,
                ctx.now,
            ));

            ui = ui
                .row(vec![
                    filter_btn("🔎 Запрос", FilterAct::Go(FilterStep::Query)),
                    filter_btn(
                        format!("📌 Статус: {}", ru::status_query_label(builder.spec.status)),
                        FilterAct::Go(FilterStep::Status),
                    ),
                ])
                .row(vec![
                    filter_btn("🗂 Тип списка", FilterAct::Go(FilterStep::ListKind)),
                    filter_btn("📋 Список", FilterAct::Go(FilterStep::List)),
                ])
                .row(vec![
                    filter_btn("👤 Исполнитель", FilterAct::Go(FilterStep::Assignee)),
                    filter_btn("🚦 Приоритет", FilterAct::Go(FilterStep::Priority)),
                ])
                .row(vec![
                    filter_btn("🏷 Теги", FilterAct::Go(FilterStep::Tags)),
                    filter_btn("📅 Срок", FilterAct::Go(FilterStep::Due)),
                ])
                .row(vec![
                    filter_btn("↕️ Сортировка", FilterAct::Go(FilterStep::Sort)),
                    filter_btn("♻️ Сбросить", FilterAct::Reset),
                ]);

            if builder.editing_view_id.is_some() {
                ui.row(vec![
                    filter_btn("💾 Сохранить", FilterAct::StartSave),
                    filter_btn("✏️ Переименовать", FilterAct::Go(FilterStep::SaveName)),
                ])
                .row(vec![
                    filter_btn(ru::APPLY_BUTTON, FilterAct::Apply),
                    filter_btn("✖ Отмена", FilterAct::Cancel),
                ])
            } else {
                ui.row(vec![
                    filter_btn(ru::APPLY_BUTTON, FilterAct::Apply),
                    filter_btn("💾 Сохранить вид", FilterAct::StartSave),
                ])
                .row(vec![filter_btn("✖ Отмена", FilterAct::Cancel)])
            }
        }
        FilterStep::Query => {
            let mut ui = Ui::new().heading("Поисковый запрос");
            if let Some(error) = &builder.error {
                ui = ui.text(format!("⚠️ {error}"));
            }
            if let Some(query) = &builder.spec.q {
                ui = ui.text(format!("Текущий: «{}»", clip(query, 60)));
            }
            ui = ui.text(format!(
                "Отправьте текст запроса (до {MAX_QUERY} символов)."
            ));
            let mut row = Vec::new();
            if builder.spec.q.is_some() {
                row.push(filter_btn("🗑 Очистить", FilterAct::ClearQuery));
            }
            row.push(filter_btn(ru::BACK_BUTTON, FilterAct::Back));
            ui.row(row)
        }
        FilterStep::Status => {
            let mut ui = Ui::new().heading("Статус");
            let status_btn = |value: StatusQuery| {
                let mark = if builder.spec.status == value {
                    "● "
                } else {
                    ""
                };
                filter_btn(
                    format!("{mark}{}", ru::status_query_label(value)),
                    FilterAct::SetStatus(value),
                )
            };
            ui = ui
                .row(vec![
                    status_btn(StatusQuery::Open),
                    status_btn(StatusQuery::Done),
                    status_btn(StatusQuery::All),
                ])
                .row(vec![filter_btn(ru::BACK_BUTTON, FilterAct::Back)]);
            ui
        }
        FilterStep::ListKind => {
            let mut ui = Ui::new().heading("Тип списка");
            let kind_btn = |kind: Option<ListKind>| {
                let mark = if builder.spec.list_kind == kind {
                    "● "
                } else {
                    ""
                };
                let label = kind.map_or("Любой", ru::list_kind_label);
                filter_btn(format!("{mark}{label}"), FilterAct::SetListKind(kind))
            };
            ui = ui
                .row(vec![kind_btn(None)])
                .row(vec![
                    kind_btn(Some(ListKind::Tasks)),
                    kind_btn(Some(ListKind::Shopping)),
                ])
                .row(vec![
                    kind_btn(Some(ListKind::Checklist)),
                    kind_btn(Some(ListKind::Events)),
                ])
                .row(vec![filter_btn(ru::BACK_BUTTON, FilterAct::Back)]);
            ui
        }
        FilterStep::List => {
            let mut ui = Ui::new().heading("Список");
            let visible: Vec<List> = lists::list(&mut *ctx.conn, household_id)
                .await?
                .into_iter()
                .filter(|list| !list.is_archived)
                .collect();
            let any_mark = if builder.spec.list_id.is_none() {
                "● "
            } else {
                ""
            };
            ui = ui.row(vec![filter_btn(
                format!("{any_mark}Любой список"),
                FilterAct::SetList(None),
            )]);

            let (start, end, page_idx, pages) = page_bounds(visible.len(), builder.lists_page);
            for list in &visible[start..end] {
                let mark = if builder.spec.list_id == Some(list.id) {
                    "● "
                } else {
                    ""
                };
                let icon = match list.kind {
                    ListKind::Tasks => "📋",
                    ListKind::Events => "🗓",
                    ListKind::Shopping | ListKind::Checklist => "🛒",
                };
                ui = ui.row(vec![filter_btn(
                    format!("{mark}{icon} {}", clip(&list.name, 30)),
                    FilterAct::SetList(Some(list.id)),
                )]);
            }
            ui = builder_pager(ui, page_idx, pages, FilterAct::ListsPage);
            ui.row(vec![filter_btn(ru::BACK_BUTTON, FilterAct::Back)])
        }
        FilterStep::Assignee => {
            let mut ui = Ui::new().heading("Исполнитель");
            let mark_for = |target: AssigneeFilter| {
                if builder.spec.assignee == target {
                    "● "
                } else {
                    ""
                }
            };
            ui = ui.row(vec![
                filter_btn(
                    format!("{}Любой", mark_for(AssigneeFilter::Any)),
                    FilterAct::SetAssignee(AssigneeFilter::Any),
                ),
                filter_btn(
                    format!("{}Мои", mark_for(AssigneeFilter::Mine)),
                    FilterAct::SetAssignee(AssigneeFilter::Mine),
                ),
                filter_btn(
                    format!("{}Общие", mark_for(AssigneeFilter::Unassigned)),
                    FilterAct::SetAssignee(AssigneeFilter::Unassigned),
                ),
            ]);
            for member in users::list_active(&mut *ctx.conn, household_id).await? {
                let target = AssigneeFilter::User(member.id);
                ui = ui.row(vec![filter_btn(
                    format!("{}{}", mark_for(target), clip(&member.display_name, 30)),
                    FilterAct::SetAssignee(target),
                )]);
            }
            ui.row(vec![filter_btn(ru::BACK_BUTTON, FilterAct::Back)])
        }
        FilterStep::Priority => {
            let mut ui = Ui::new().heading("Приоритет");
            let prio_btn = |priority: ItemPriority| {
                let mark = if builder.spec.priorities.contains(&priority) {
                    "✓ "
                } else {
                    ""
                };
                filter_btn(
                    format!("{mark}{}", priority_label(priority)),
                    FilterAct::TogglePriority(priority),
                )
            };
            ui = ui
                .row(vec![
                    prio_btn(ItemPriority::Low),
                    prio_btn(ItemPriority::Normal),
                ])
                .row(vec![
                    prio_btn(ItemPriority::High),
                    prio_btn(ItemPriority::Urgent),
                ])
                .row(vec![filter_btn(ru::APPLY_BUTTON, FilterAct::Back)]);
            ui
        }
        FilterStep::Tags => {
            let mut ui = Ui::new().heading("Теги");
            if let Some(error) = &builder.error {
                ui = ui.text(format!("⚠️ {error}"));
            }
            let known = tags::list(&mut *ctx.conn, household_id).await?;
            let mut names: Vec<String> = known.into_iter().map(|tag| tag.name).collect();
            for tag in &builder.spec.tags {
                if !names.contains(tag) {
                    names.push(tag.clone());
                }
            }
            if names.is_empty() {
                ui = ui.text("В пространстве пока нет тегов.");
            } else {
                let (start, end, page_idx, pages) = page_bounds(names.len(), builder.tags_page);
                for chunk in names[start..end].chunks(2) {
                    ui = ui.row(
                        chunk
                            .iter()
                            .map(|name| {
                                let mark = if builder.spec.tags.contains(name) {
                                    "✓ "
                                } else {
                                    ""
                                };
                                filter_btn(
                                    format!("{mark}{}", clip(name, 24)),
                                    FilterAct::ToggleTag(name.clone()),
                                )
                            })
                            .collect(),
                    );
                }
                ui = ui.text(format!(
                    "Выбрано: {} из {MAX_TAGS}",
                    builder.spec.tags.len()
                ));
                ui = builder_pager(ui, page_idx, pages, FilterAct::TagsPage);
            }
            ui.row(vec![filter_btn(ru::APPLY_BUTTON, FilterAct::Back)])
        }
        FilterStep::Due => {
            let mut ui = Ui::new().heading("Срок");
            if builder.spec.due.is_none()
                && let Some(range) =
                    format_due_range(builder.spec.due_from, builder.spec.due_to, ctx.tz, ctx.now)
            {
                ui = ui.text(format!("Текущий диапазон: {range}"));
            }
            let due_btn = |preset: DuePreset| {
                let mark = if builder.spec.due == Some(preset) {
                    "● "
                } else {
                    ""
                };
                filter_btn(
                    format!("{mark}{}", ru::due_preset_label(preset)),
                    FilterAct::SetDue(Some(preset)),
                )
            };
            let any_mark = if builder.spec.due.is_none()
                && builder.spec.due_from.is_none()
                && builder.spec.due_to.is_none()
            {
                "● "
            } else {
                ""
            };
            ui = ui
                .row(vec![due_btn(DuePreset::Overdue), due_btn(DuePreset::Today)])
                .row(vec![
                    due_btn(DuePreset::Tomorrow),
                    due_btn(DuePreset::Next7Days),
                ])
                .row(vec![due_btn(DuePreset::NoDue), due_btn(DuePreset::HasDue)])
                .row(vec![filter_btn(
                    format!("{any_mark}Любой срок"),
                    FilterAct::SetDue(None),
                )])
                .row(vec![filter_btn(ru::BACK_BUTTON, FilterAct::Back)]);
            ui
        }
        FilterStep::Sort => {
            let mut ui = Ui::new().heading("Сортировка");
            let sort_btn = |sort: SearchSort| {
                let mark = if builder.spec.sort == sort {
                    "● "
                } else {
                    ""
                };
                filter_btn(
                    format!("{mark}{}", ru::search_sort_label(sort)),
                    FilterAct::SetSort(sort),
                )
            };
            ui = ui
                .row(vec![sort_btn(SearchSort::Default)])
                .row(vec![
                    sort_btn(SearchSort::DueAsc),
                    sort_btn(SearchSort::PriorityDesc),
                ])
                .row(vec![
                    sort_btn(SearchSort::CreatedDesc),
                    sort_btn(SearchSort::UpdatedDesc),
                ])
                .row(vec![filter_btn(ru::BACK_BUTTON, FilterAct::Back)]);
            ui
        }
        FilterStep::SaveScope => {
            let mut ui = Ui::new().heading("Сохранить вид");
            if let Some(error) = &builder.error {
                ui = ui.text(format!("⚠️ {error}"));
            }
            ui.text("Кому будет доступен этот вид?")
                .row(vec![
                    filter_btn(
                        format!(
                            "🏠 {}",
                            ru::saved_view_scope_label(SavedViewScope::Household)
                        ),
                        FilterAct::SetSaveScope(SavedViewScope::Household),
                    ),
                    filter_btn(
                        format!(
                            "👤 {}",
                            ru::saved_view_scope_label(SavedViewScope::Personal)
                        ),
                        FilterAct::SetSaveScope(SavedViewScope::Personal),
                    ),
                ])
                .row(vec![
                    filter_btn(ru::BACK_BUTTON, FilterAct::Back),
                    filter_btn("✖ Отмена", FilterAct::Cancel),
                ])
        }
        FilterStep::SaveName => {
            let heading = if builder.editing_view_id.is_some() {
                "Переименовать вид"
            } else {
                "Название вида"
            };
            let mut ui = Ui::new().heading(heading);
            if let Some(error) = &builder.error {
                ui = ui.text(format!("⚠️ {error}"));
            }
            ui.text(format!(
                "Отправьте название вида (до {} символов).",
                saved_views::MAX_SAVED_VIEW_NAME
            ))
            .row(vec![
                filter_btn(ru::BACK_BUTTON, FilterAct::Back),
                filter_btn("✖ Отмена", FilterAct::Cancel),
            ])
        }
    };

    // На случай если ошибка не была выведена на подшаге.
    if !matches!(
        builder.step,
        FilterStep::Hub
            | FilterStep::Query
            | FilterStep::Tags
            | FilterStep::SaveScope
            | FilterStep::SaveName
    ) && let Some(error) = &builder.error
    {
        ui = ui.text(format!("⚠️ {error}"));
    }

    Ok(ui)
}

fn builder_pager(ui: Ui, page: usize, pages: usize, make: impl Fn(u32) -> FilterAct) -> Ui {
    if pages <= 1 {
        return ui;
    }
    let mut row = Vec::new();
    if page > 0 {
        row.push(filter_btn("←", make(u32::try_from(page - 1).unwrap_or(0))));
    }
    if page + 1 < pages {
        row.push(filter_btn("→", make(u32::try_from(page + 1).unwrap_or(0))));
    }
    ui.text(format!("Страница {} из {pages}", page + 1))
        .row(row)
}

fn format_due_range(
    due_from: Option<DateTime<Utc>>,
    due_to: Option<DateTime<Utc>>,
    tz: Tz,
    now: DateTime<Utc>,
) -> Option<String> {
    let from = due_from.and_then(|dt| ru::due_label(Some(dt), None, tz, now));
    let to = due_to.and_then(|dt| ru::due_label(Some(dt), None, tz, now));
    match (from, to) {
        (Some(from), Some(to)) => Some(format!("с {from} до {to}")),
        (Some(from), None) => Some(format!("с {from}")),
        (None, Some(to)) => Some(format!("до {to}")),
        (None, None) => None,
    }
}

fn filter_summary(
    spec: &FilterSpec,
    list_names: &HashMap<Uuid, String>,
    member_names: &HashMap<Uuid, String>,
    tz: Tz,
    now: DateTime<Utc>,
) -> String {
    let mut parts = Vec::new();
    if let Some(q) = &spec.q {
        parts.push(format!("Запрос: «{}»", clip(q, 32)));
    }
    parts.push(format!("Статус: {}", ru::status_query_label(spec.status)));
    if let Some(kind) = spec.list_kind {
        parts.push(format!("Тип: {}", ru::list_kind_label(kind)));
    }
    if let Some(list_id) = spec.list_id {
        let name = list_names
            .get(&list_id)
            .map_or("недоступен", String::as_str);
        parts.push(format!("Список: {}", clip(name, 24)));
    }
    match spec.assignee {
        AssigneeFilter::Any => {}
        AssigneeFilter::Mine => parts.push("Исполнитель: Мои".to_owned()),
        AssigneeFilter::Unassigned => parts.push("Исполнитель: Общие".to_owned()),
        AssigneeFilter::User(uid) => {
            let name = member_names.get(&uid).map_or("недоступен", String::as_str);
            parts.push(format!("Исполнитель: {}", clip(name, 24)));
        }
    }
    if !spec.priorities.is_empty() {
        let labels: Vec<&str> = spec
            .priorities
            .iter()
            .copied()
            .map(priority_label)
            .collect();
        parts.push(format!("Приоритет: {}", labels.join(", ")));
    }
    if !spec.tags.is_empty() {
        parts.push(format!("Теги: {}", spec.tags.join(", ")));
    }
    if let Some(due) = spec.due {
        parts.push(format!("Срок: {}", ru::due_preset_label(due)));
    } else if let Some(range) = format_due_range(spec.due_from, spec.due_to, tz, now) {
        parts.push(format!("Срок: {range}"));
    }
    if spec.sort != SearchSort::Default {
        parts.push(format!("Сортировка: {}", ru::search_sort_label(spec.sort)));
    }
    parts.join("\n")
}

async fn visible_list_kind(
    conn: &mut sqlx::PgConnection,
    household_id: Uuid,
    list_id: Uuid,
) -> Result<Option<ListKind>, Fail> {
    match lists::get_visible(conn, household_id, list_id).await {
        Ok(list) => Ok(Some(list.kind)),
        Err(DomainError::NotFound) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn rename_filter_payload(builder: &FilterBuilder) -> Option<FilterSpec> {
    builder.filter_dirty.then(|| builder.spec.clone())
}

/// Обработать действие внутри конструктора фильтров.
pub async fn on_filter_action(ctx: &mut Ctx<'_>, act: FilterAct) -> Result<(), Fail> {
    let Some(mut builder) = load_builder(ctx).await? else {
        return super::forms::expired(ctx).await;
    };
    let household_id = ctx.household()?.id;
    let user_id = ctx.user()?.id;

    match act {
        FilterAct::Go(step) => {
            builder.step = step;
            builder.error = None;
            if step == FilterStep::Tags {
                builder.tags_page = 0;
            } else if step == FilterStep::List {
                builder.lists_page = 0;
            }
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::SetStatus(status) => {
            builder.spec.status = status;
            builder.filter_dirty = true;
            builder.step = FilterStep::Hub;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::SetListKind(kind) => {
            let selected_list_kind = match builder.spec.list_id {
                Some(list_id) => visible_list_kind(&mut *ctx.conn, household_id, list_id).await?,
                None => None,
            };
            apply_list_kind(&mut builder.spec, kind, selected_list_kind);
            builder.filter_dirty = true;
            builder.step = FilterStep::Hub;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::SetList(list_id) => {
            let resolved_kind = match list_id {
                Some(id) => visible_list_kind(&mut *ctx.conn, household_id, id).await?,
                None => None,
            };
            apply_list(&mut builder.spec, list_id, resolved_kind);
            builder.filter_dirty = true;
            builder.step = FilterStep::Hub;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::SetAssignee(assignee) => {
            let selected_list_kind = match builder.spec.list_id {
                Some(list_id) => visible_list_kind(&mut *ctx.conn, household_id, list_id).await?,
                None => None,
            };
            apply_assignee(&mut builder.spec, assignee, selected_list_kind);
            builder.filter_dirty = true;
            builder.step = FilterStep::Hub;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::TogglePriority(priority) => {
            toggle_priority(&mut builder.spec.priorities, priority);
            builder.filter_dirty = true;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::ToggleTag(tag) => {
            if let Err(message) = toggle_tag(&mut builder.spec.tags, &tag) {
                builder.error = Some(message);
            } else {
                builder.filter_dirty = true;
                builder.error = None;
            }
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::TagsPage(page) => {
            builder.tags_page = page;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::ListsPage(page) => {
            builder.lists_page = page;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::SetDue(due) => {
            apply_due(&mut builder.spec, due);
            builder.filter_dirty = true;
            builder.step = FilterStep::Hub;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::SetSort(sort) => {
            builder.spec.sort = sort;
            builder.filter_dirty = true;
            builder.step = FilterStep::Hub;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::ClearQuery => {
            builder.spec.q = None;
            builder.filter_dirty = true;
            builder.step = FilterStep::Hub;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::Reset => {
            builder.spec = FilterSpec::default();
            builder.filter_dirty = true;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::Apply => match builder.spec.clone().normalize_and_validate() {
            Ok(spec) => {
                clear_builder(ctx).await?;
                let query = spec.q.clone().unwrap_or_default();
                let status = StatusFilter::from_query(spec.status);
                ctx.present(Screen::Results {
                    query,
                    status,
                    page: 0,
                    filter: Some(Box::new(spec)),
                })
                .await
            }
            Err(error) => {
                builder.error = Some(format_save_error(&error));
                put_builder(ctx, &builder).await?;
                ctx.present(Screen::Form).await
            }
        },
        FilterAct::StartSave => {
            if let Some(view_id) = builder.editing_view_id {
                match saved_views::update(
                    &mut *ctx.conn,
                    household_id,
                    view_id,
                    Some(user_id),
                    None,
                    Some(builder.spec.clone()),
                    ctx.now,
                )
                .await
                {
                    Ok(_) => {
                        clear_builder(ctx).await?;
                        ctx.toast("Вид сохранён");
                        ctx.present(Screen::SavedView { view_id, page: 0 }).await
                    }
                    Err(DomainError::NotFound) => {
                        clear_builder(ctx).await?;
                        ctx.toast("Вид не найден");
                        ctx.present(Screen::Views { page: 0 }).await
                    }
                    Err(error @ (DomainError::Validation(_) | DomainError::Conflict { .. })) => {
                        builder.error = Some(format_save_error(&error));
                        put_builder(ctx, &builder).await?;
                        ctx.present(Screen::Form).await
                    }
                    Err(error) => Err(error.into()),
                }
            } else {
                match builder.spec.clone().normalize_and_validate() {
                    Ok(spec) => {
                        builder.spec = spec;
                        builder.step = FilterStep::SaveScope;
                        builder.error = None;
                        put_builder(ctx, &builder).await?;
                        ctx.present(Screen::Form).await
                    }
                    Err(error) => {
                        builder.error = Some(format_save_error(&error));
                        put_builder(ctx, &builder).await?;
                        ctx.present(Screen::Form).await
                    }
                }
            }
        }
        FilterAct::SetSaveScope(scope) => {
            builder.save_scope = Some(scope);
            builder.step = FilterStep::SaveName;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::Back => {
            builder.error = None;
            builder.step =
                if builder.step == FilterStep::SaveName && builder.editing_view_id.is_none() {
                    FilterStep::SaveScope
                } else {
                    FilterStep::Hub
                };
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterAct::Cancel => {
            clear_builder(ctx).await?;
            ctx.present(builder.back).await
        }
    }
}

/// Обработка текста в форме `Form::FilterBuilder`.
pub async fn builder_on_text(
    ctx: &mut Ctx<'_>,
    mut builder: FilterBuilder,
    text: &str,
) -> Result<(), Fail> {
    match builder.step {
        FilterStep::Query => {
            if text.contains('\0') {
                builder.error = Some("Запрос содержит недопустимый символ.".into());
                put_builder(ctx, &builder).await?;
                return ctx.present(Screen::Form).await;
            }
            let trimmed = text.trim();
            if trimmed.chars().count() > MAX_QUERY {
                builder.error = Some(format!(
                    "Запрос слишком длинный: не больше {MAX_QUERY} символов."
                ));
                put_builder(ctx, &builder).await?;
                return ctx.present(Screen::Form).await;
            }
            builder.spec.q = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            builder.filter_dirty = true;
            builder.step = FilterStep::Hub;
            builder.error = None;
            put_builder(ctx, &builder).await?;
            ctx.present(Screen::Form).await
        }
        FilterStep::SaveName => {
            let household_id = ctx.household()?.id;
            let user_id = ctx.user()?.id;
            if let Some(view_id) = builder.editing_view_id {
                // Если фильтр в конструкторе не менялся, не передаём `filter`,
                // чтобы не перезатереть конкурентную правку другим участником
                // и не перевалидировать устаревшую ссылку при переименовании.
                let next_filter = rename_filter_payload(&builder);
                match saved_views::update(
                    &mut *ctx.conn,
                    household_id,
                    view_id,
                    Some(user_id),
                    Some(text),
                    next_filter,
                    ctx.now,
                )
                .await
                {
                    Ok(_) => {
                        clear_builder(ctx).await?;
                        ctx.toast("Вид обновлён");
                        ctx.present(Screen::SavedView { view_id, page: 0 }).await
                    }
                    Err(DomainError::NotFound) => {
                        clear_builder(ctx).await?;
                        ctx.toast("Вид не найден");
                        ctx.present(Screen::Views { page: 0 }).await
                    }
                    Err(error @ (DomainError::Validation(_) | DomainError::Conflict { .. })) => {
                        builder.error = Some(format_save_error(&error));
                        put_builder(ctx, &builder).await?;
                        ctx.present(Screen::Form).await
                    }
                    Err(error) => Err(error.into()),
                }
            } else {
                let scope = builder.save_scope.unwrap_or(SavedViewScope::Personal);
                let owner_user_id = match scope {
                    SavedViewScope::Household => None,
                    SavedViewScope::Personal => Some(user_id),
                };
                match saved_views::create(
                    &mut *ctx.conn,
                    household_id,
                    scope,
                    owner_user_id,
                    text,
                    builder.spec.clone(),
                    ctx.now,
                )
                .await
                {
                    Ok(created) => {
                        clear_builder(ctx).await?;
                        ctx.toast("Вид сохранён");
                        ctx.present(Screen::SavedView {
                            view_id: created.id,
                            page: 0,
                        })
                        .await
                    }
                    Err(error @ (DomainError::Validation(_) | DomainError::Conflict { .. })) => {
                        builder.error = Some(format_save_error(&error));
                        put_builder(ctx, &builder).await?;
                        ctx.present(Screen::Form).await
                    }
                    Err(error) => Err(error.into()),
                }
            }
        }
        FilterStep::Hub
        | FilterStep::Status
        | FilterStep::ListKind
        | FilterStep::List
        | FilterStep::Assignee
        | FilterStep::Priority
        | FilterStep::Tags
        | FilterStep::Due
        | FilterStep::Sort
        | FilterStep::SaveScope => {
            ctx.banner(ru::FILTER_BLOCKED_BANNER);
            ctx.present(Screen::Form).await
        }
    }
}

// ---------------------------------------------------------------------
// Согласованность полей фильтра и тексты ошибок
// ---------------------------------------------------------------------

fn apply_list_kind(
    spec: &mut FilterSpec,
    kind: Option<ListKind>,
    selected_list_kind: Option<ListKind>,
) {
    spec.list_kind = kind;
    if kind.is_some_and(|k| k != ListKind::Tasks) && spec.assignee == AssigneeFilter::Mine {
        spec.assignee = AssigneeFilter::Any;
    }
    if let Some(target_kind) = kind
        && spec.list_id.is_some()
        && selected_list_kind != Some(target_kind)
    {
        spec.list_id = None;
    }
}

fn apply_list(spec: &mut FilterSpec, list_id: Option<Uuid>, resolved_kind: Option<ListKind>) {
    match (list_id, resolved_kind) {
        (Some(id), Some(kind)) => {
            spec.list_id = Some(id);
            spec.list_kind = Some(kind);
            if kind != ListKind::Tasks && spec.assignee == AssigneeFilter::Mine {
                spec.assignee = AssigneeFilter::Any;
            }
        }
        _ => {
            spec.list_id = None;
        }
    }
}

fn apply_assignee(
    spec: &mut FilterSpec,
    assignee: AssigneeFilter,
    selected_list_kind: Option<ListKind>,
) {
    spec.assignee = assignee;
    if assignee == AssigneeFilter::Mine {
        if spec.list_kind.is_some_and(|k| k != ListKind::Tasks) {
            spec.list_kind = None;
        }
        if spec.list_id.is_some() && selected_list_kind != Some(ListKind::Tasks) {
            spec.list_id = None;
        }
    }
}

fn apply_due(spec: &mut FilterSpec, due: Option<DuePreset>) {
    spec.due = due;
    spec.due_from = None;
    spec.due_to = None;
}

fn toggle_priority(priorities: &mut Vec<ItemPriority>, priority: ItemPriority) {
    if let Some(pos) = priorities.iter().position(|item| *item == priority) {
        priorities.remove(pos);
    } else {
        priorities.push(priority);
    }
}

fn toggle_tag(tags: &mut Vec<String>, tag: &str) -> Result<(), String> {
    if let Some(pos) = tags.iter().position(|existing| existing == tag) {
        tags.remove(pos);
        return Ok(());
    }
    if tags.len() >= MAX_TAGS {
        return Err(format!("Можно выбрать не больше {MAX_TAGS} тегов."));
    }
    tags.push(tag.to_owned());
    Ok(())
}

fn format_save_error(error: &DomainError) -> String {
    match error {
        DomainError::Conflict { message, .. } if message.contains("already exists") => {
            "Вид с таким названием уже существует.".to_owned()
        }
        DomainError::Conflict { .. } => format!(
            "Достигнут лимит: не больше {} сохранённых видов в этой области.",
            saved_views::MAX_SAVED_VIEWS_PER_SCOPE
        ),
        DomainError::Validation(message) if message.contains("saved view name") => format!(
            "Название вида — от 1 до {} символов.",
            saved_views::MAX_SAVED_VIEW_NAME
        ),
        DomainError::Validation(message) if message.contains("list") => {
            "Выбранный список больше недоступен. Выберите другой или сбросьте фильтр.".to_owned()
        }
        DomainError::Validation(message) if message.contains("assignee") => {
            "Выбранный участник больше недоступен. Выберите другого или сбросьте фильтр.".to_owned()
        }
        DomainError::Validation(_) => "Проверьте параметры фильтра и название вида.".to_owned(),
        _ => "Не удалось сохранить вид. Попробуйте ещё раз.".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    #[test]
    fn mine_assignee_clears_incompatible_list_kind_and_list_id() {
        let mut spec = FilterSpec {
            list_kind: Some(ListKind::Shopping),
            list_id: Some(Uuid::now_v7()),
            ..FilterSpec::default()
        };
        apply_assignee(&mut spec, AssigneeFilter::Mine, Some(ListKind::Shopping));
        assert_eq!(spec.assignee, AssigneeFilter::Mine);
        assert_eq!(spec.list_kind, None);
        assert_eq!(spec.list_id, None);

        let tasks_list = Uuid::now_v7();
        let mut tasks_spec = FilterSpec {
            list_kind: Some(ListKind::Tasks),
            list_id: Some(tasks_list),
            ..FilterSpec::default()
        };
        apply_assignee(&mut tasks_spec, AssigneeFilter::Mine, Some(ListKind::Tasks));
        assert_eq!(tasks_spec.list_kind, Some(ListKind::Tasks));
        assert_eq!(tasks_spec.list_id, Some(tasks_list));
    }

    #[test]
    fn non_tasks_list_kind_clears_mine_assignee_and_mismatched_list() {
        let mut spec = FilterSpec {
            assignee: AssigneeFilter::Mine,
            list_id: Some(Uuid::now_v7()),
            list_kind: Some(ListKind::Tasks),
            ..FilterSpec::default()
        };
        apply_list_kind(&mut spec, Some(ListKind::Events), Some(ListKind::Tasks));
        assert_eq!(spec.list_kind, Some(ListKind::Events));
        assert_eq!(spec.assignee, AssigneeFilter::Any);
        assert_eq!(spec.list_id, None);
    }

    #[test]
    fn selecting_list_syncs_list_kind_and_clears_mine_for_non_tasks() {
        let shopping_id = Uuid::now_v7();
        let mut spec = FilterSpec {
            assignee: AssigneeFilter::Mine,
            ..FilterSpec::default()
        };
        apply_list(&mut spec, Some(shopping_id), Some(ListKind::Shopping));
        assert_eq!(spec.list_id, Some(shopping_id));
        assert_eq!(spec.list_kind, Some(ListKind::Shopping));
        assert_eq!(spec.assignee, AssigneeFilter::Any);
    }

    #[test]
    fn setting_due_preset_clears_explicit_range() {
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap();
        let mut spec = FilterSpec {
            due_from: Some(now),
            due_to: Some(now + chrono::Duration::days(2)),
            ..FilterSpec::default()
        };
        apply_due(&mut spec, Some(DuePreset::Today));
        assert_eq!(spec.due, Some(DuePreset::Today));
        assert_eq!(spec.due_from, None);
        assert_eq!(spec.due_to, None);
    }

    #[test]
    fn toggle_priority_and_tags_enforce_limits() {
        let mut priorities = Vec::new();
        toggle_priority(&mut priorities, ItemPriority::Urgent);
        toggle_priority(&mut priorities, ItemPriority::High);
        assert_eq!(priorities, vec![ItemPriority::Urgent, ItemPriority::High]);
        toggle_priority(&mut priorities, ItemPriority::Urgent);
        assert_eq!(priorities, vec![ItemPriority::High]);

        let mut tags = Vec::new();
        for i in 0..MAX_TAGS {
            assert!(toggle_tag(&mut tags, &format!("t{i}")).is_ok());
        }
        assert!(toggle_tag(&mut tags, "overflow").is_err());
        assert!(toggle_tag(&mut tags, "t0").is_ok());
        assert_eq!(tags.len(), MAX_TAGS - 1);
    }

    #[test]
    fn filter_summary_displays_explicit_due_range() {
        let tz: Tz = "Europe/Moscow".parse().expect("tz");
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 9, 0, 0).unwrap();
        let from = Utc.with_ymd_and_hms(2026, 12, 10, 7, 0, 0).unwrap(); // 10:00 MSK today
        let to = Utc.with_ymd_and_hms(2026, 12, 11, 15, 0, 0).unwrap(); // 18:00 MSK tomorrow
        let empty_lists = HashMap::new();
        let empty_members = HashMap::new();

        let both = FilterSpec {
            due_from: Some(from),
            due_to: Some(to),
            ..FilterSpec::default()
        };
        let summary_both = filter_summary(&both, &empty_lists, &empty_members, tz, now);
        assert!(
            summary_both.contains("Срок: с сегодня, 10:00 до завтра, 18:00"),
            "unexpected summary: {summary_both}"
        );

        let from_only = FilterSpec {
            due_from: Some(from),
            ..FilterSpec::default()
        };
        let summary_from = filter_summary(&from_only, &empty_lists, &empty_members, tz, now);
        assert!(
            summary_from.contains("Срок: с сегодня, 10:00"),
            "unexpected summary: {summary_from}"
        );
        assert!(!summary_from.contains(" до "));

        let to_only = FilterSpec {
            due_to: Some(to),
            ..FilterSpec::default()
        };
        let summary_to = filter_summary(&to_only, &empty_lists, &empty_members, tz, now);
        assert!(
            summary_to.contains("Срок: до завтра, 18:00"),
            "unexpected summary: {summary_to}"
        );
    }

    #[test]
    fn rename_filter_payload_respects_filter_dirty() {
        let spec = FilterSpec {
            q: Some("молоко".to_owned()),
            ..FilterSpec::default()
        };
        let mut builder = FilterBuilder {
            spec: spec.clone(),
            step: FilterStep::SaveName,
            back: Screen::Menu,
            editing_view_id: Some(Uuid::now_v7()),
            save_scope: None,
            tags_page: 0,
            lists_page: 0,
            error: None,
            filter_dirty: false,
        };
        assert_eq!(rename_filter_payload(&builder), None);

        builder.filter_dirty = true;
        assert_eq!(rename_filter_payload(&builder), Some(spec));

        // Legacy JSON without `filter_dirty` defaults to `false`.
        let mut raw = serde_json::to_value(&builder).expect("serialize");
        raw.as_object_mut().unwrap().remove("filter_dirty");
        let legacy: FilterBuilder = serde_json::from_value(raw).expect("deserialize");
        assert!(!legacy.filter_dirty);
        assert_eq!(rename_filter_payload(&legacy), None);
    }
}
