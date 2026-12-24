//! Режим массового выбора (`Form::BulkSelect`) и отмена массовой операции (`Action::BulkUndo`).

use serde_json::Value;
use uuid::Uuid;

use crate::domain::bulk::{
    BulkDuePreset, BulkOperation, BulkReschedule, BulkTarget, MAX_BULK_ITEMS,
};
use crate::domain::error::DomainError;
use crate::domain::models::{List, ListKind};
use crate::domain::search::{AssigneeFilter, FilterSpec, SearchSort, StatusQuery};
use crate::storage::repositories::{bulk as bulk_repo, items, lists, saved_views, users};
use crate::telegram::rich::{Button, button};
use crate::telegram::ru;
use crate::telegram::views::{self as view_store, Lookup};

use super::model::{
    Action, BulkAct, BulkSelect, BulkSource, BulkStep, Form, PAGE_SIZE, Screen, Ui,
};
use super::screens::{clip, nav_row};
use super::{Ctx, Fail};

const LIMIT_BANNER: &str = "Можно выбрать не более 100 элементов";
const SELECT_ALL_OVERFLOW_BANNER: &str =
    "Найдено больше 100 элементов — уточните фильтр или выберите вручную";
const NO_COMPATIBLE_LIST_BANNER: &str = "Нет другого списка того же вида";
const VIEW_GONE_BANNER: &str = "Вид был удалён или больше недоступен";
const LIST_GONE_BANNER: &str = "Список был удалён или отправлен в архив";

fn bulk_btn(label: impl Into<String>, act: BulkAct) -> Button<Action> {
    button(label, Action::Bulk(act))
}

async fn put_state(ctx: &mut Ctx<'_>, state: &BulkSelect) -> Result<(), Fail> {
    let form = Form::BulkSelect(Box::new(state.clone()));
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

async fn clear_state(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    view_store::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
    Ok(())
}

async fn load_state(ctx: &mut Ctx<'_>) -> Result<Option<BulkSelect>, Fail> {
    match view_store::conversation(&mut *ctx.conn, ctx.chat_id, ctx.now).await? {
        Lookup::Active(conversation) if conversation.telegram_user_id == ctx.sender.id => {
            match super::forms::parse(conversation.data) {
                Some(Form::BulkSelect(state)) => Ok(Some(*state)),
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

enum ResolvedSource {
    Spec(FilterSpec),
    Gone {
        banner: &'static str,
        fallback: Screen,
    },
}

async fn resolve_source(ctx: &mut Ctx<'_>, source: &BulkSource) -> Result<ResolvedSource, Fail> {
    let household_id = ctx.household()?.id;
    let user_id = ctx.user()?.id;
    match source {
        BulkSource::BuiltIn(preset) => Ok(ResolvedSource::Spec(preset.filter_spec())),
        BulkSource::SavedView(view_id) => {
            match saved_views::get_visible(&mut *ctx.conn, household_id, *view_id, Some(user_id))
                .await
            {
                Ok(view) => Ok(ResolvedSource::Spec(view.filter)),
                Err(DomainError::NotFound) => Ok(ResolvedSource::Gone {
                    banner: VIEW_GONE_BANNER,
                    fallback: Screen::Views { page: 0 },
                }),
                Err(error) => Err(error.into()),
            }
        }
        BulkSource::Filter(spec) => Ok(ResolvedSource::Spec((**spec).clone())),
        BulkSource::TaskList(list_id) => {
            match lists::get_visible(&mut *ctx.conn, household_id, *list_id).await {
                Ok(list) if list.kind == ListKind::Tasks => Ok(ResolvedSource::Spec(FilterSpec {
                    status: StatusQuery::Open,
                    list_id: Some(*list_id),
                    list_kind: Some(ListKind::Tasks),
                    sort: SearchSort::DueAsc,
                    ..FilterSpec::default()
                })),
                Ok(_) | Err(DomainError::NotFound) => Ok(ResolvedSource::Gone {
                    banner: LIST_GONE_BANNER,
                    fallback: Screen::Menu,
                }),
                Err(error) => Err(error.into()),
            }
        }
        BulkSource::Mine => Ok(ResolvedSource::Spec(FilterSpec {
            status: StatusQuery::Open,
            list_kind: Some(ListKind::Tasks),
            assignee: AssigneeFilter::Mine,
            sort: SearchSort::DueAsc,
            ..FilterSpec::default()
        })),
    }
}

/// Проверить доступность экрана возврата без возврата `Fail::User`.
///
/// После записи в БД (`bulk::apply` / `bulk::undo`) возврат `Fail::User`
/// откатил бы `SAVEPOINT bot_step`; недоступный список или вид заменяется на
/// `Screen::Menu`, а ошибки БД пробрасываются как `Fail::Infra`.
pub(super) async fn resolve_safe_back(ctx: &mut Ctx<'_>, back: &Screen) -> Result<Screen, Fail> {
    let Some(household_id) = ctx.household.as_ref().map(|household| household.id) else {
        return Ok(Screen::Menu);
    };
    let user_id = ctx.user.as_ref().map(|user| user.id);
    match back {
        Screen::List { list_id, .. } => {
            match lists::get_visible(&mut *ctx.conn, household_id, *list_id).await {
                Ok(_) => Ok(back.clone()),
                Err(DomainError::Database(error)) => Err(Fail::Infra(error)),
                Err(_) => Ok(Screen::Menu),
            }
        }
        Screen::SavedView { view_id, .. } => {
            match saved_views::get_visible(&mut *ctx.conn, household_id, *view_id, user_id).await {
                Ok(_) => Ok(back.clone()),
                Err(DomainError::Database(error)) => Err(Fail::Infra(error)),
                Err(_) => Ok(Screen::Menu),
            }
        }
        _ => Ok(back.clone()),
    }
}

async fn present_safe(ctx: &mut Ctx<'_>, safe_back: Screen) -> Result<(), Fail> {
    let banner_backup = ctx.banner.clone();
    match ctx.present(safe_back).await {
        Ok(()) => Ok(()),
        Err(Fail::Infra(error)) => Err(Fail::Infra(error)),
        Err(Fail::User(_)) => {
            ctx.banner = banner_backup;
            ctx.present(Screen::Menu).await
        }
    }
}

/// Открыть режим массового выбора.
pub async fn start(ctx: &mut Ctx<'_>, source: BulkSource, back: Screen) -> Result<(), Fail> {
    ctx.user()?;
    ctx.household()?;
    if let ResolvedSource::Gone { banner, fallback } = resolve_source(ctx, &source).await? {
        clear_state(ctx).await?;
        ctx.banner(banner);
        return ctx.present(fallback).await;
    }
    let state = BulkSelect {
        source,
        page: 0,
        selected: Vec::new(),
        step: BulkStep::Selecting,
        back,
    };
    put_state(ctx, &state).await?;
    ctx.present(Screen::Form).await
}

/// Обработать свободный текст при открытом режиме массового выбора.
pub async fn on_text(ctx: &mut Ctx<'_>, state: BulkSelect) -> Result<(), Fail> {
    if (state.step == BulkStep::Selecting || state.selected.is_empty())
        && let ResolvedSource::Gone { banner, fallback } =
            resolve_source(ctx, &state.source).await?
    {
        clear_state(ctx).await?;
        ctx.banner(banner);
        return ctx.present(fallback).await;
    }
    put_state(ctx, &state).await?;
    ctx.banner(ru::BULK_BLOCKED_BANNER);
    ctx.present(Screen::Form).await
}

/// Отрисовать форму `Form::BulkSelect`.
pub async fn view(ctx: &mut Ctx<'_>, state: &BulkSelect) -> Result<Ui, Fail> {
    let effective_step = if state.selected.is_empty() {
        BulkStep::Selecting
    } else {
        state.step
    };

    match effective_step {
        BulkStep::Selecting => view_selecting(ctx, state).await,
        BulkStep::PickDue => Ok(view_pick_due()),
        BulkStep::PickList => view_pick_list(ctx, state).await,
        BulkStep::PickAssignee => view_pick_assignee(ctx).await,
        BulkStep::ConfirmDelete => view_confirm_delete(ctx, state).await,
    }
}

async fn view_selecting(ctx: &mut Ctx<'_>, state: &BulkSelect) -> Result<Ui, Fail> {
    let household = ctx.household()?.clone();
    let user_id = ctx.user()?.id;
    let spec = match resolve_source(ctx, &state.source).await? {
        ResolvedSource::Spec(spec) => spec,
        ResolvedSource::Gone { banner, fallback } => {
            clear_state(ctx).await?;
            return Ok(Ui::new()
                .heading(banner)
                .row(nav_row(&Screen::Form, fallback)));
        }
    };

    let page_size = u32::try_from(PAGE_SIZE).unwrap_or(8);
    let filtered = items::list_filtered_page(
        &mut *ctx.conn,
        household.id,
        ctx.tz.name(),
        &household.timezone,
        ctx.now,
        &spec,
        Some(user_id),
        state.page,
        page_size,
    )
    .await?;

    let mut ui = Ui::new().heading(ru::bulk_heading(state.selected.len(), filtered.total));

    if filtered.hits.is_empty() {
        ui = ui.text("Ничего не нашлось");
    } else {
        for hit in &filtered.hits {
            let mark = if state.selected.contains(&hit.item.id) {
                "☑"
            } else {
                "☐"
            };
            let label = format!(
                "{mark} {}",
                super::views::format_hit_label(hit, ctx.tz, ctx.now)
            );
            ui = ui.row(vec![bulk_btn(
                label,
                BulkAct::Toggle {
                    item_id: hit.item.id,
                },
            )]);
        }

        let current_page = usize::try_from(filtered.page).unwrap_or(0);
        let total_usize = usize::try_from(filtered.total).unwrap_or(0);
        let pages = total_usize.div_ceil(PAGE_SIZE).max(1);
        if pages > 1 {
            let mut row = Vec::new();
            if current_page > 0 {
                row.push(bulk_btn(
                    "←",
                    BulkAct::Page {
                        page: u32::try_from(current_page - 1).unwrap_or(0),
                    },
                ));
            }
            if current_page + 1 < pages {
                row.push(bulk_btn(
                    "→",
                    BulkAct::Page {
                        page: u32::try_from(current_page + 1).unwrap_or(0),
                    },
                ));
            }
            ui = ui
                .text(format!("Страница {} из {pages}", current_page + 1))
                .row(row);
        }
    }

    ui = ui.row(vec![
        bulk_btn(ru::BULK_SELECT_PAGE_BUTTON, BulkAct::SelectPage),
        bulk_btn(
            ru::bulk_select_all_button(filtered.total),
            BulkAct::SelectAll,
        ),
        bulk_btn(ru::BULK_CLEAR_BUTTON, BulkAct::Clear),
    ]);

    if state.selected.is_empty() {
        ui = ui.row(vec![bulk_btn("✖ Отмена", BulkAct::Cancel)]);
    } else {
        ui = ui
            .row(vec![
                bulk_btn(
                    ru::BULK_DUE_BUTTON,
                    BulkAct::Step {
                        step: BulkStep::PickDue,
                    },
                ),
                bulk_btn(
                    ru::BULK_MOVE_LIST_BUTTON,
                    BulkAct::Step {
                        step: BulkStep::PickList,
                    },
                ),
            ])
            .row(vec![
                bulk_btn(
                    ru::BULK_ASSIGN_BUTTON,
                    BulkAct::Step {
                        step: BulkStep::PickAssignee,
                    },
                ),
                bulk_btn("✓ Выполнено", BulkAct::Complete),
            ])
            .row(vec![
                bulk_btn(
                    ru::BULK_DELETE_BUTTON,
                    BulkAct::Step {
                        step: BulkStep::ConfirmDelete,
                    },
                ),
                bulk_btn("✖ Отмена", BulkAct::Cancel),
            ]);
    }

    Ok(ui)
}

fn view_pick_due() -> Ui {
    Ui::new()
        .heading("Перенести срок")
        .row(vec![
            bulk_btn(
                ru::bulk_due_preset_label(BulkDuePreset::Today),
                BulkAct::Due {
                    preset: BulkDuePreset::Today,
                },
            ),
            bulk_btn(
                ru::bulk_due_preset_label(BulkDuePreset::Tomorrow),
                BulkAct::Due {
                    preset: BulkDuePreset::Tomorrow,
                },
            ),
        ])
        .row(vec![
            bulk_btn(
                ru::bulk_due_preset_label(BulkDuePreset::NextWeek),
                BulkAct::Due {
                    preset: BulkDuePreset::NextWeek,
                },
            ),
            bulk_btn(
                ru::bulk_due_preset_label(BulkDuePreset::Clear),
                BulkAct::Due {
                    preset: BulkDuePreset::Clear,
                },
            ),
        ])
        .row(vec![bulk_btn(
            ru::BACK_BUTTON,
            BulkAct::Step {
                step: BulkStep::Selecting,
            },
        )])
}

async fn load_compatible_move_lists(
    ctx: &mut Ctx<'_>,
    household_id: Uuid,
    selected: &[Uuid],
) -> Result<Vec<List>, Fail> {
    let selected_items =
        bulk_repo::distinct_list_kinds_for_ids(&mut *ctx.conn, household_id, selected).await?;
    if selected_items.is_empty() {
        return Ok(Vec::new());
    }
    let visible_lists: Vec<List> = lists::list(&mut *ctx.conn, household_id)
        .await?
        .into_iter()
        .filter(|list| !list.is_archived && list.deleted_at.is_none())
        .collect();
    Ok(compatible_move_lists(&selected_items, &visible_lists))
}

async fn view_pick_list(ctx: &mut Ctx<'_>, state: &BulkSelect) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let candidates = load_compatible_move_lists(ctx, household_id, &state.selected).await?;
    let mut ui = Ui::new().heading("Переместить в список");
    if candidates.is_empty() {
        ui = ui.text(NO_COMPATIBLE_LIST_BANNER);
    } else {
        for list in candidates {
            let icon = match list.kind {
                ListKind::Tasks => "📋",
                ListKind::Events => "🗓",
                ListKind::Shopping | ListKind::Checklist => "🛒",
            };
            ui = ui.row(vec![bulk_btn(
                format!("{icon} {}", clip(&list.name, 30)),
                BulkAct::MoveList { list_id: list.id },
            )]);
        }
    }
    Ok(ui.row(vec![bulk_btn(
        ru::BACK_BUTTON,
        BulkAct::Step {
            step: BulkStep::Selecting,
        },
    )]))
}

async fn view_pick_assignee(ctx: &mut Ctx<'_>) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let mut ui = Ui::new()
        .heading("Назначить исполнителя")
        .row(vec![bulk_btn(
            "👥 Общая",
            BulkAct::Assign {
                assignee_user_id: None,
            },
        )]);
    for member in users::list_active(&mut *ctx.conn, household_id).await? {
        ui = ui.row(vec![bulk_btn(
            clip(&member.display_name, 30),
            BulkAct::Assign {
                assignee_user_id: Some(member.id),
            },
        )]);
    }
    Ok(ui.row(vec![bulk_btn(
        ru::BACK_BUTTON,
        BulkAct::Step {
            step: BulkStep::Selecting,
        },
    )]))
}

async fn view_confirm_delete(ctx: &mut Ctx<'_>, state: &BulkSelect) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let has_recurring =
        bulk_repo::any_recurring_in_ids(&mut *ctx.conn, household_id, &state.selected).await?;

    let mut ui = Ui::new()
        .heading("Удалить выбранные?")
        .text(format!("Выбрано элементов: {}.", state.selected.len()));
    if has_recurring {
        ui = ui.text("⚠️ Среди выбранных есть повторяющиеся — будет удалена вся серия.");
    }
    Ok(ui.row(vec![
        bulk_btn("🗑 Да, удалить", BulkAct::DeleteConfirm),
        bulk_btn(
            ru::BACK_BUTTON,
            BulkAct::Step {
                step: BulkStep::Selecting,
            },
        ),
    ]))
}

/// Обработать нажатие кнопки внутри `Form::BulkSelect`.
pub async fn on_action(ctx: &mut Ctx<'_>, act: BulkAct) -> Result<(), Fail> {
    let Some(mut state) = load_state(ctx).await? else {
        return super::forms::expired(ctx).await;
    };

    match act {
        BulkAct::Cancel => {
            clear_state(ctx).await?;
            let safe_back = resolve_safe_back(ctx, &state.back).await?;
            return ctx.present(safe_back).await;
        }
        BulkAct::Due { preset } => {
            return apply_operation(
                ctx,
                state,
                BulkOperation::Reschedule(BulkReschedule::Preset(preset)),
            )
            .await;
        }
        BulkAct::MoveList { list_id } => {
            return apply_operation(ctx, state, BulkOperation::MoveList { list_id }).await;
        }
        BulkAct::Assign { assignee_user_id } => {
            return apply_operation(ctx, state, BulkOperation::Assign { assignee_user_id }).await;
        }
        BulkAct::Complete => {
            return apply_operation(ctx, state, BulkOperation::Complete).await;
        }
        BulkAct::DeleteConfirm => {
            return apply_operation(ctx, state, BulkOperation::Delete).await;
        }
        _ => {}
    }

    let household = ctx.household()?.clone();
    let user_id = ctx.user()?.id;
    let spec = match resolve_source(ctx, &state.source).await? {
        ResolvedSource::Spec(spec) => spec,
        ResolvedSource::Gone { banner, fallback } => {
            clear_state(ctx).await?;
            ctx.banner(banner);
            return ctx.present(fallback).await;
        }
    };

    match act {
        BulkAct::Toggle { item_id } => {
            state.step = BulkStep::Selecting;
            if !toggle_item(&mut state.selected, item_id, MAX_BULK_ITEMS) {
                ctx.banner(LIMIT_BANNER);
            }
            put_state(ctx, &state).await?;
            ctx.present(Screen::Form).await
        }
        BulkAct::Page { page } => {
            state.page = page;
            state.step = BulkStep::Selecting;
            put_state(ctx, &state).await?;
            ctx.present(Screen::Form).await
        }
        BulkAct::SelectPage => {
            let page_size = u32::try_from(PAGE_SIZE).unwrap_or(8);
            let filtered = items::list_filtered_page(
                &mut *ctx.conn,
                household.id,
                ctx.tz.name(),
                &household.timezone,
                ctx.now,
                &spec,
                Some(user_id),
                state.page,
                page_size,
            )
            .await?;
            state.page = filtered.page;
            state.step = BulkStep::Selecting;
            let page_ids: Vec<Uuid> = filtered.hits.iter().map(|hit| hit.item.id).collect();
            if !page_ids.is_empty() && !toggle_page(&mut state.selected, &page_ids, MAX_BULK_ITEMS)
            {
                ctx.banner(LIMIT_BANNER);
            }
            put_state(ctx, &state).await?;
            ctx.present(Screen::Form).await
        }
        BulkAct::SelectAll => {
            state.step = BulkStep::Selecting;
            match items::matching_ids(
                &mut *ctx.conn,
                household.id,
                ctx.tz.name(),
                &household.timezone,
                ctx.now,
                &spec,
                Some(user_id),
                MAX_BULK_ITEMS,
            )
            .await
            {
                Ok(ids) => state.selected = ids,
                Err(DomainError::Validation(_)) => ctx.banner(SELECT_ALL_OVERFLOW_BANNER),
                Err(error) => return Err(error.into()),
            }
            put_state(ctx, &state).await?;
            ctx.present(Screen::Form).await
        }
        BulkAct::Clear => {
            state.selected.clear();
            state.step = BulkStep::Selecting;
            put_state(ctx, &state).await?;
            ctx.present(Screen::Form).await
        }
        BulkAct::Step { step } => {
            if step != BulkStep::Selecting && state.selected.is_empty() {
                state.step = BulkStep::Selecting;
                put_state(ctx, &state).await?;
                return ctx.present(Screen::Form).await;
            }
            if step == BulkStep::PickList {
                let candidates =
                    load_compatible_move_lists(ctx, household.id, &state.selected).await?;
                if candidates.is_empty() {
                    state.step = BulkStep::Selecting;
                    put_state(ctx, &state).await?;
                    ctx.banner(NO_COMPATIBLE_LIST_BANNER);
                    return ctx.present(Screen::Form).await;
                }
            }
            state.step = step;
            put_state(ctx, &state).await?;
            ctx.present(Screen::Form).await
        }
        BulkAct::Due { .. }
        | BulkAct::MoveList { .. }
        | BulkAct::Assign { .. }
        | BulkAct::Complete
        | BulkAct::DeleteConfirm
        | BulkAct::Cancel => unreachable!("handled above"),
    }
}

async fn apply_operation(
    ctx: &mut Ctx<'_>,
    mut state: BulkSelect,
    operation: BulkOperation,
) -> Result<(), Fail> {
    if state.selected.is_empty() {
        state.step = BulkStep::Selecting;
        put_state(ctx, &state).await?;
        return ctx.present(Screen::Form).await;
    }

    let household = ctx.household()?.clone();
    let user_id = ctx.user()?.id;
    let actor = ctx.actor()?;

    sqlx::query("SAVEPOINT bulk_apply")
        .execute(&mut *ctx.conn)
        .await?;
    let apply_result = bulk_repo::apply(
        &mut *ctx.conn,
        household.id,
        &actor,
        &BulkTarget::ItemIds(state.selected.clone()),
        Some(user_id),
        &operation,
        false,
        &household.timezone,
        ctx.now,
    )
    .await;

    let result = match apply_result {
        Ok(result) => {
            sqlx::query("RELEASE SAVEPOINT bulk_apply")
                .execute(&mut *ctx.conn)
                .await?;
            result
        }
        Err(DomainError::Database(error)) => return Err(Fail::Infra(error)),
        Err(DomainError::Validation(_)) => {
            sqlx::query("ROLLBACK TO SAVEPOINT bulk_apply")
                .execute(&mut *ctx.conn)
                .await?;
            sqlx::query("RELEASE SAVEPOINT bulk_apply")
                .execute(&mut *ctx.conn)
                .await?;
            state.step = BulkStep::Selecting;
            put_state(ctx, &state).await?;
            ctx.banner("Не удалось применить операцию: проверьте выбор и попробуйте снова.");
            return ctx.present(Screen::Form).await;
        }
        Err(error) => return Err(error.into()),
    };

    // Запись в БД уже выполнена: с этого момента нельзя возвращать `Fail::User`,
    // чтобы `Ctx::in_step` не откатил `SAVEPOINT bot_step`.
    clear_state(ctx).await?;
    let safe_back = resolve_safe_back(ctx, &state.back).await?;
    let banner_text =
        ru::bulk_applied_banner(&operation, result.applied_count, result.skipped.len());
    if let Some(bulk_operation_id) = result.bulk_operation_id {
        ctx.banner_with(
            banner_text,
            vec![button(
                ru::BULK_UNDO_BUTTON,
                Action::BulkUndo {
                    bulk_operation_id,
                    back: safe_back.clone(),
                },
            )],
        );
    } else {
        ctx.banner(banner_text);
    }
    present_safe(ctx, safe_back).await
}

/// Отменить массовую операцию по кнопке в баннере.
pub async fn undo(ctx: &mut Ctx<'_>, bulk_operation_id: Uuid, back: Screen) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;

    match bulk_repo::undo(
        &mut *ctx.conn,
        household_id,
        &actor,
        bulk_operation_id,
        ctx.now,
    )
    .await
    {
        Ok(result) => {
            ctx.banner(ru::bulk_undone_banner(
                result.undone_count,
                result.skipped.len(),
            ));
        }
        Err(DomainError::Conflict { details, .. }) => {
            ctx.banner(undo_conflict_message(&details));
        }
        Err(DomainError::NotFound) => {
            ctx.banner("Нечего отменять");
        }
        Err(DomainError::Forbidden(_)) => {
            ctx.banner("Отменить может только автор операции или владелец");
        }
        Err(DomainError::Database(error)) => return Err(Fail::Infra(error)),
        Err(_) => {
            ctx.banner("Не удалось отменить операцию");
        }
    }

    let safe_back = resolve_safe_back(ctx, &back).await?;
    present_safe(ctx, safe_back).await
}

fn toggle_item(selected: &mut Vec<Uuid>, item_id: Uuid, max: usize) -> bool {
    if let Some(pos) = selected.iter().position(|id| *id == item_id) {
        selected.remove(pos);
        return true;
    }
    if selected.len() >= max {
        return false;
    }
    selected.push(item_id);
    true
}

fn toggle_page(selected: &mut Vec<Uuid>, page_ids: &[Uuid], max: usize) -> bool {
    let mut missing = Vec::new();
    for &id in page_ids {
        if !selected.contains(&id) && !missing.contains(&id) {
            missing.push(id);
        }
    }
    if missing.is_empty() {
        selected.retain(|id| !page_ids.contains(id));
        return true;
    }
    if selected.len() + missing.len() > max {
        return false;
    }
    selected.extend(missing);
    true
}

fn compatible_move_lists(selected_items: &[(Uuid, ListKind)], visible_lists: &[List]) -> Vec<List> {
    visible_lists
        .iter()
        .filter(|candidate| !candidate.is_archived && candidate.deleted_at.is_none())
        .filter(|candidate| {
            selected_items.iter().any(|(item_list_id, item_kind)| {
                *item_kind == candidate.kind && *item_list_id != candidate.id
            })
        })
        .cloned()
        .collect()
}

fn undo_conflict_message(details: &Value) -> &'static str {
    let reason = details.get("reason").and_then(Value::as_str);
    match reason {
        Some(items::UNDO_WINDOW_EXPIRED) => "Время отмены истекло",
        Some(bulk_repo::ALREADY_UNDONE) => "Операция уже отменена",
        _ => "Операцию уже нельзя отменить",
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use serde_json::json;

    use super::*;

    fn sample_list(kind: ListKind, name: &str, archived: bool) -> List {
        let now = Utc::now();
        List {
            id: Uuid::new_v4(),
            household_id: Uuid::nil(),
            kind,
            name: name.to_owned(),
            is_default: false,
            is_archived: archived,
            position: 0,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        }
    }

    #[test]
    fn toggle_item_enforces_limit_and_allows_unselect() {
        let mut selected: Vec<Uuid> = (0..MAX_BULK_ITEMS).map(|_| Uuid::new_v4()).collect();
        let extra = Uuid::new_v4();

        assert!(!toggle_item(&mut selected, extra, MAX_BULK_ITEMS));
        assert_eq!(selected.len(), MAX_BULK_ITEMS);
        assert!(!selected.contains(&extra));

        let first = selected[0];
        assert!(toggle_item(&mut selected, first, MAX_BULK_ITEMS));
        assert_eq!(selected.len(), MAX_BULK_ITEMS - 1);
        assert!(!selected.contains(&first));

        assert!(toggle_item(&mut selected, extra, MAX_BULK_ITEMS));
        assert_eq!(selected.len(), MAX_BULK_ITEMS);
        assert!(selected.contains(&extra));
    }

    #[test]
    fn toggle_page_unions_missing_or_deselects_full_page_without_partial_overflow() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();
        let other = Uuid::new_v4();

        // Union: `a` уже выбран, `b` и `c` добавляются.
        let mut selected = vec![other, a];
        assert!(toggle_page(&mut selected, &[a, b, c], 10));
        assert_eq!(selected, vec![other, a, b, c]);

        // Все на странице выбраны: снимается только текущая страница, `other` остаётся.
        assert!(toggle_page(&mut selected, &[a, b, c], 10));
        assert_eq!(selected, vec![other]);

        // Переполнение лимита: ничего не добавляется частично.
        let mut near_limit: Vec<Uuid> = (0..MAX_BULK_ITEMS - 1).map(|_| Uuid::new_v4()).collect();
        let snapshot = near_limit.clone();
        assert!(!toggle_page(&mut near_limit, &[a, b], MAX_BULK_ITEMS));
        assert_eq!(near_limit, snapshot);

        // Точная граница лимита (`99 + 1 == 100`): разрешено.
        assert!(toggle_page(&mut near_limit, &[a], MAX_BULK_ITEMS));
        assert_eq!(near_limit.len(), MAX_BULK_ITEMS);
        assert!(near_limit.contains(&a));
    }

    #[test]
    fn compatible_move_lists_returns_only_lists_that_change_at_least_one_item() {
        let tasks_a = sample_list(ListKind::Tasks, "Задачи", false);
        let tasks_b = sample_list(ListKind::Tasks, "Дача", false);
        let tasks_archived = sample_list(ListKind::Tasks, "Архив", true);
        let events_a = sample_list(ListKind::Events, "События", false);
        let shopping_a = sample_list(ListKind::Shopping, "Покупки", false);
        let all = vec![
            tasks_a.clone(),
            tasks_b.clone(),
            tasks_archived,
            events_a.clone(),
            shopping_a,
        ];

        // Все выбранные задачи уже в `tasks_a` -> доступен только `tasks_b`.
        let only_in_a = compatible_move_lists(&[(tasks_a.id, ListKind::Tasks)], &all);
        let ids: Vec<Uuid> = only_in_a.iter().map(|l| l.id).collect();
        assert_eq!(ids, vec![tasks_b.id]);

        // Выбраны задачи из `tasks_a` и `tasks_b` -> доступны оба списка.
        let mixed_tasks = compatible_move_lists(
            &[(tasks_a.id, ListKind::Tasks), (tasks_b.id, ListKind::Tasks)],
            &all,
        );
        let ids: Vec<Uuid> = mixed_tasks.iter().map(|l| l.id).collect();
        assert_eq!(ids, vec![tasks_a.id, tasks_b.id]);

        // Единственный список событий -> переносить некуда.
        let only_events = compatible_move_lists(&[(events_a.id, ListKind::Events)], &all);
        assert!(only_events.is_empty());
    }

    #[test]
    fn undo_conflict_message_maps_known_reasons() {
        assert_eq!(
            undo_conflict_message(&json!({ "reason": items::UNDO_WINDOW_EXPIRED })),
            "Время отмены истекло"
        );
        assert_eq!(
            undo_conflict_message(&json!({ "reason": bulk_repo::ALREADY_UNDONE })),
            "Операция уже отменена"
        );
        assert_eq!(
            undo_conflict_message(&json!({ "reason": "other" })),
            "Операцию уже нельзя отменить"
        );
        assert_eq!(
            undo_conflict_message(&Value::Null),
            "Операцию уже нельзя отменить"
        );
    }
}
