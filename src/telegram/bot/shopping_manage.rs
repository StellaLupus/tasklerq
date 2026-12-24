//! Управление отделами, магазинами, режимом сортировки покупок и быстрой
//! сменой категории на карточке.

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::models::{Field, ItemPatch, ItemStatus, ListKind};
use crate::domain::shopping::{ShoppingCategory, ShoppingSortMode, ShoppingUserSettings};
use crate::storage::repositories::shopping::{self, MoveDirection};
use crate::storage::repositories::{items, lists, users};
use crate::telegram::rich::button;
use crate::telegram::ru;

use super::model::{Action, PAGE_SIZE, Screen, ShoppingTextTarget, Ui, screen_heading_names};
use super::screens::{back_button, clip, list_back, nav_row, page_bounds, pager};
use super::{Ctx, Fail, card};

fn fallback_screen(screen: &Screen) -> Option<Screen> {
    match screen {
        Screen::ShoppingCategory { back, .. }
        | Screen::ConfirmDeleteCategory { back, .. }
        | Screen::ShoppingStore { back, .. }
        | Screen::ConfirmDeleteStore { back, .. }
        | Screen::ShoppingStoreOrder { back, .. }
        | Screen::ShoppingCategories { back, .. }
        | Screen::ShoppingStores { back, .. }
        | Screen::ShoppingManage { back }
        | Screen::ItemCategory { back, .. }
        | Screen::Item { back, .. } => Some((**back).clone()),
        Screen::ShoppingMode { from_lists, .. } => Some(list_back(*from_lists)),
        Screen::Menu => None,
        _ => Some(Screen::Menu),
    }
}

/// Безопасно отрисовать экран возврата после мутации или при блокировке текста.
///
/// При конкурентном удалении отдела, магазина, списка или элемента мягко
/// деградирует вверх по цепочке `back` до `Screen::Menu` без возврата
/// `Fail::User`, чтобы не откатить `SAVEPOINT bot_step`.
pub(super) async fn present_safe(ctx: &mut Ctx<'_>, mut target: Screen) -> Result<(), Fail> {
    let banner_backup = ctx.banner.clone();
    for _ in 0..8 {
        match ctx.present(target.clone()).await {
            Ok(()) => return Ok(()),
            Err(Fail::Infra(error)) => return Err(Fail::Infra(error)),
            Err(Fail::User(_)) => {
                ctx.banner = banner_backup.clone();
                match fallback_screen(&target) {
                    Some(next) if next != target => target = next,
                    _ => return ctx.present(Screen::Menu).await,
                }
            }
        }
    }
    ctx.banner = banner_backup;
    ctx.present(Screen::Menu).await
}

fn shopping_list_in_chain(screen: &Screen) -> Option<Uuid> {
    match screen {
        Screen::ShoppingMode { list_id, .. } | Screen::List { list_id, .. } => Some(*list_id),
        Screen::ShoppingManage { back }
        | Screen::ShoppingCategories { back, .. }
        | Screen::ShoppingCategory { back, .. }
        | Screen::ConfirmDeleteCategory { back, .. }
        | Screen::ShoppingStores { back, .. }
        | Screen::ShoppingStore { back, .. }
        | Screen::ShoppingStoreOrder { back, .. }
        | Screen::ConfirmDeleteStore { back, .. }
        | Screen::ItemCategory { back, .. }
        | Screen::Item { back, .. } => shopping_list_in_chain(back),
        _ => None,
    }
}

async fn parent_list_name(ctx: &mut Ctx<'_>, screen: &Screen) -> Result<Option<String>, Fail> {
    let Some(list_id) = shopping_list_in_chain(screen) else {
        return Ok(None);
    };
    let household_id = ctx.household()?.id;
    match lists::get_visible(&mut *ctx.conn, household_id, list_id).await {
        Ok(list) => Ok(Some(list.name)),
        Err(DomainError::NotFound) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Отрисовать один из экранов управления покупками.
pub async fn render(ctx: &mut Ctx<'_>, screen: &Screen) -> Result<Ui, Fail> {
    ctx.user()?;
    ctx.household()?;
    match screen {
        Screen::ShoppingMode {
            list_id,
            from_lists,
        } => render_mode(ctx, *list_id, *from_lists).await,
        Screen::ShoppingManage { back } => render_manage(ctx, screen, back).await,
        Screen::ShoppingCategories { page, back } => render_categories(ctx, *page, back).await,
        Screen::ShoppingCategory { category_id, back } => {
            render_category(ctx, screen, *category_id, back).await
        }
        Screen::ConfirmDeleteCategory { category_id, back } => {
            render_confirm_delete_category(ctx, screen, *category_id, back).await
        }
        Screen::ShoppingStores { page, back } => render_stores(ctx, *page, back).await,
        Screen::ShoppingStore { store_id, back } => {
            render_store(ctx, screen, *store_id, back).await
        }
        Screen::ConfirmDeleteStore { store_id, back } => {
            render_confirm_delete_store(ctx, screen, *store_id, back).await
        }
        Screen::ShoppingStoreOrder {
            store_id,
            selected_category_id,
            page,
            back,
        } => render_store_order(ctx, *store_id, *selected_category_id, *page, back).await,
        Screen::ItemCategory {
            item_id,
            page,
            back,
        } => render_item_category(ctx, *item_id, *page, back).await,
        _ => Ok(Ui::new()),
    }
}

async fn render_mode(ctx: &mut Ctx<'_>, list_id: Uuid, from_lists: bool) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let list = lists::get_visible(&mut *ctx.conn, household_id, list_id).await?;
    let stores = shopping::list_stores(&mut *ctx.conn, household_id).await?;
    let raw_mode =
        ShoppingUserSettings::from_user_settings(&ctx.user()?.settings).mode_for(list_id);
    let active_mode = match raw_mode {
        ShoppingSortMode::Store(store_id) if !stores.iter().any(|store| store.id == store_id) => {
            ShoppingSortMode::Category
        }
        other => other,
    };

    let screen = Screen::ShoppingMode {
        list_id,
        from_lists,
    };
    let mark = |active: bool| if active { "✓ " } else { "" };

    let mut ui = Ui::new()
        .heading(screen.trail("Сортировка", Some(&list.name)))
        .text("Выберите порядок отображения покупок для себя:")
        .row(vec![
            button(
                format!(
                    "{}{}",
                    mark(active_mode == ShoppingSortMode::Category),
                    ru::SHOPPING_MODE_CATEGORY
                ),
                Action::ShoppingSetMode {
                    list_id,
                    from_lists,
                    mode: ShoppingSortMode::Category,
                },
            ),
            button(
                format!(
                    "{}{}",
                    mark(active_mode == ShoppingSortMode::Default),
                    ru::SHOPPING_MODE_DEFAULT
                ),
                Action::ShoppingSetMode {
                    list_id,
                    from_lists,
                    mode: ShoppingSortMode::Default,
                },
            ),
        ]);

    for store in &stores {
        let is_active = active_mode == ShoppingSortMode::Store(store.id);
        ui = ui.row(vec![button(
            format!("{}🏪 {}", mark(is_active), clip(&store.name, 24)),
            Action::ShoppingSetMode {
                list_id,
                from_lists,
                mode: ShoppingSortMode::Store(store.id),
            },
        )]);
    }

    ui = ui
        .row(vec![back_button(
            "⚙️ Магазины и отделы",
            Screen::ShoppingManage {
                back: Box::new(screen.clone()),
            },
        )])
        .row(nav_row(
            &screen,
            Screen::List {
                list_id,
                page: 0,
                edit: false,
                from_lists,
            },
        ));
    Ok(ui)
}

async fn render_manage(ctx: &mut Ctx<'_>, screen: &Screen, back: &Screen) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let categories = shopping::list_categories(&mut *ctx.conn, household_id).await?;
    let stores = shopping::list_stores(&mut *ctx.conn, household_id).await?;
    let parent_name = parent_list_name(ctx, screen).await?;

    Ok(screen_heading_names(
        screen,
        "Магазины и отделы",
        parent_name.as_deref(),
        None,
        None,
    )
    .row(vec![
        back_button(
            &format!("🗂 Отделы ({})", categories.len()),
            Screen::ShoppingCategories {
                page: 0,
                back: Box::new(screen.clone()),
            },
        ),
        back_button(
            &format!("🏪 Магазины ({})", stores.len()),
            Screen::ShoppingStores {
                page: 0,
                back: Box::new(screen.clone()),
            },
        ),
    ])
    .row(nav_row(screen, back.clone())))
}

async fn render_categories(ctx: &mut Ctx<'_>, page: u32, back: &Screen) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let categories = shopping::list_categories(&mut *ctx.conn, household_id).await?;
    let (start, end, page, pages) = page_bounds(categories.len(), page);
    let here = |page: usize| Screen::ShoppingCategories {
        page: u32::try_from(page).unwrap_or(0),
        back: Box::new(back.clone()),
    };
    let current = here(page);
    let parent_name = parent_list_name(ctx, &current).await?;

    let mut ui = screen_heading_names(
        &current,
        &format!("Отделы · {}", categories.len()),
        parent_name.as_deref(),
        None,
        None,
    );
    if categories.is_empty() {
        ui = ui.text("Отделов пока нет.");
    } else {
        for category in &categories[start..end] {
            ui = ui.row(vec![back_button(
                &clip(&category.name, 34),
                Screen::ShoppingCategory {
                    category_id: category.id,
                    back: Box::new(current.clone()),
                },
            )]);
        }
    }
    let ui = pager(ui, page, pages, here);
    Ok(ui
        .row(vec![button(
            "➕ Новый отдел",
            Action::ShoppingTextStart {
                target: ShoppingTextTarget::NewCategory,
                back: current.clone(),
            },
        )])
        .row(nav_row(&current, back.clone())))
}

async fn render_category(
    ctx: &mut Ctx<'_>,
    screen: &Screen,
    category_id: Uuid,
    back: &Screen,
) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let categories = shopping::list_categories(&mut *ctx.conn, household_id).await?;
    let (idx, category) = categories
        .iter()
        .enumerate()
        .find(|(_, cat)| cat.id == category_id)
        .ok_or(DomainError::NotFound)?;
    let parent_name = parent_list_name(ctx, screen).await?;

    Ok(screen_heading_names(
        screen,
        &clip(&category.name, 40),
        parent_name.as_deref(),
        None,
        None,
    )
    .text(format!("Позиция: {} из {}", idx + 1, categories.len()))
    .row(vec![
        button(
            "⬆️ Выше",
            Action::ShoppingCategoryMove {
                category_id,
                up: true,
                back: back.clone(),
            },
        ),
        button(
            "⬇️ Ниже",
            Action::ShoppingCategoryMove {
                category_id,
                up: false,
                back: back.clone(),
            },
        ),
    ])
    .row(vec![
        button(
            "✏️ Переименовать",
            Action::ShoppingTextStart {
                target: ShoppingTextTarget::RenameCategory(category_id),
                back: screen.clone(),
            },
        ),
        back_button(
            "🗑 Удалить",
            Screen::ConfirmDeleteCategory {
                category_id,
                back: Box::new(screen.clone()),
            },
        ),
    ])
    .row(nav_row(screen, back.clone())))
}

async fn render_confirm_delete_category(
    ctx: &mut Ctx<'_>,
    screen: &Screen,
    category_id: Uuid,
    back: &Screen,
) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let category = shopping::get_category(&mut *ctx.conn, household_id, category_id).await?;
    let parent_name = parent_list_name(ctx, screen).await?;
    let after_delete = match back {
        Screen::ShoppingCategory {
            back: list_back, ..
        } => (**list_back).clone(),
        other => other.clone(),
    };

    Ok(screen_heading_names(
        screen,
        &format!("Удалить отдел «{}»?", clip(&category.name, 40)),
        parent_name.as_deref(),
        None,
        None,
    )
    .text("Позиции покупок из этого отдела останутся в разделе «Без категории».")
    .row(vec![
        button(
            "🗑 Да, удалить",
            Action::ShoppingCategoryDelete {
                category_id,
                back: after_delete,
            },
        ),
        back_button("✖ Отмена", back.clone()),
    ])
    .row(nav_row(screen, back.clone())))
}

async fn render_stores(ctx: &mut Ctx<'_>, page: u32, back: &Screen) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let stores = shopping::list_stores(&mut *ctx.conn, household_id).await?;
    let (start, end, page, pages) = page_bounds(stores.len(), page);
    let here = |page: usize| Screen::ShoppingStores {
        page: u32::try_from(page).unwrap_or(0),
        back: Box::new(back.clone()),
    };
    let current = here(page);
    let parent_name = parent_list_name(ctx, &current).await?;

    let mut ui = screen_heading_names(
        &current,
        &format!("Магазины · {}", stores.len()),
        parent_name.as_deref(),
        None,
        None,
    );
    if stores.is_empty() {
        ui = ui.text("Магазинов пока нет.");
    } else {
        for store in &stores[start..end] {
            ui = ui.row(vec![back_button(
                &format!("🏪 {}", clip(&store.name, 34)),
                Screen::ShoppingStore {
                    store_id: store.id,
                    back: Box::new(current.clone()),
                },
            )]);
        }
    }
    let ui = pager(ui, page, pages, here);
    Ok(ui
        .row(vec![button(
            "➕ Новый магазин",
            Action::ShoppingTextStart {
                target: ShoppingTextTarget::NewStore,
                back: current.clone(),
            },
        )])
        .row(nav_row(&current, back.clone())))
}

async fn render_store(
    ctx: &mut Ctx<'_>,
    screen: &Screen,
    store_id: Uuid,
    back: &Screen,
) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let store = shopping::get_store(&mut *ctx.conn, household_id, store_id).await?;
    let parent_name = parent_list_name(ctx, screen).await?;

    Ok(screen_heading_names(
        screen,
        &format!("🏪 {}", clip(&store.name, 38)),
        parent_name.as_deref(),
        None,
        None,
    )
    .row(vec![back_button(
        "📋 Порядок отделов",
        Screen::ShoppingStoreOrder {
            store_id,
            selected_category_id: None,
            page: 0,
            back: Box::new(screen.clone()),
        },
    )])
    .row(vec![
        button(
            "✏️ Переименовать",
            Action::ShoppingTextStart {
                target: ShoppingTextTarget::RenameStore(store_id),
                back: screen.clone(),
            },
        ),
        back_button(
            "🗑 Удалить",
            Screen::ConfirmDeleteStore {
                store_id,
                back: Box::new(screen.clone()),
            },
        ),
    ])
    .row(nav_row(screen, back.clone())))
}

async fn render_confirm_delete_store(
    ctx: &mut Ctx<'_>,
    screen: &Screen,
    store_id: Uuid,
    back: &Screen,
) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let store = shopping::get_store(&mut *ctx.conn, household_id, store_id).await?;
    let parent_name = parent_list_name(ctx, screen).await?;
    let after_delete = match back {
        Screen::ShoppingStore {
            back: list_back, ..
        } => (**list_back).clone(),
        other => other.clone(),
    };

    Ok(screen_heading_names(
        screen,
        &format!("Удалить магазин «{}»?", clip(&store.name, 40)),
        parent_name.as_deref(),
        None,
        None,
    )
    .text("Участники, выбравшие этот магазин, автоматически перейдут в режим «По отделам».")
    .row(vec![
        button(
            "🗑 Да, удалить",
            Action::ShoppingStoreDelete {
                store_id,
                back: after_delete,
            },
        ),
        back_button("✖ Отмена", back.clone()),
    ])
    .row(nav_row(screen, back.clone())))
}

async fn render_store_order(
    ctx: &mut Ctx<'_>,
    store_id: Uuid,
    selected_category_id: Option<Uuid>,
    page: u32,
    back: &Screen,
) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let store = shopping::get_store(&mut *ctx.conn, household_id, store_id).await?;
    let all_categories = shopping::list_categories(&mut *ctx.conn, household_id).await?;

    let by_id: HashMap<Uuid, &ShoppingCategory> =
        all_categories.iter().map(|cat| (cat.id, cat)).collect();
    let mut seen = HashSet::with_capacity(all_categories.len());
    let mut ordered: Vec<&ShoppingCategory> = Vec::with_capacity(all_categories.len());
    for id in &store.category_ids {
        if let Some(cat) = by_id.get(id)
            && seen.insert(*id)
        {
            ordered.push(cat);
        }
    }
    for cat in &all_categories {
        if seen.insert(cat.id) {
            ordered.push(cat);
        }
    }

    let selected = selected_category_id.filter(|id| seen.contains(id));
    let (start, end, page, pages) = page_bounds(ordered.len(), page);
    let page_u32 = u32::try_from(page).unwrap_or(0);
    let here = |p: usize| Screen::ShoppingStoreOrder {
        store_id,
        selected_category_id: selected,
        page: u32::try_from(p).unwrap_or(0),
        back: Box::new(back.clone()),
    };
    let current = here(page);
    let parent_name = parent_list_name(ctx, &current).await?;

    let mut ui = screen_heading_names(
        &current,
        &format!("Порядок отделов · {}", clip(&store.name, 28)),
        parent_name.as_deref(),
        None,
        None,
    );

    if ordered.is_empty() {
        ui = ui.text("Отделов пока нет.");
    } else {
        if let Some(sel_id) = selected
            && let Some(cat) = by_id.get(&sel_id)
        {
            ui = ui.text(format!(
                "Выбран отдел «{}». Сдвигайте кнопками ниже.",
                clip(&cat.name, 34)
            ));
        } else {
            ui = ui.text("Выберите отдел, чтобы сдвинуть его кнопками ⬆️ Выше / ⬇️ Ниже.");
        }

        for (offset, cat) in ordered[start..end].iter().enumerate() {
            let pos = start + offset + 1;
            let mark = if selected == Some(cat.id) { "● " } else { "" };
            ui = ui.row(vec![button(
                format!("{mark}{pos}. {}", clip(&cat.name, 30)),
                Action::ShoppingStoreOrderSelect {
                    store_id,
                    category_id: cat.id,
                    page: page_u32,
                    back: back.clone(),
                },
            )]);
        }

        if let Some(sel_id) = selected {
            ui = ui.row(vec![
                button(
                    "⬆️ Выше",
                    Action::ShoppingStoreOrderMove {
                        store_id,
                        category_id: sel_id,
                        up: true,
                        page: page_u32,
                        back: back.clone(),
                    },
                ),
                button(
                    "⬇️ Ниже",
                    Action::ShoppingStoreOrderMove {
                        store_id,
                        category_id: sel_id,
                        up: false,
                        page: page_u32,
                        back: back.clone(),
                    },
                ),
            ]);
        }
    }

    let ui = pager(ui, page, pages, here);
    Ok(ui.row(nav_row(&current, back.clone())))
}

async fn render_item_category(
    ctx: &mut Ctx<'_>,
    item_id: Uuid,
    page: u32,
    back: &Screen,
) -> Result<Ui, Fail> {
    let household_id = ctx.household()?.id;
    let item = items::get(&mut *ctx.conn, household_id, item_id).await?;
    let list = lists::get_visible(&mut *ctx.conn, household_id, item.list_id).await?;
    if list.kind != ListKind::Shopping || item.status != ItemStatus::Open {
        return Err(Fail::User(super::CHANGED_STATE_MESSAGE.into()));
    }
    let categories = shopping::list_categories(&mut *ctx.conn, household_id).await?;
    let (start, end, page, pages) = page_bounds(categories.len(), page);
    let here = |p: usize| Screen::ItemCategory {
        item_id,
        page: u32::try_from(p).unwrap_or(0),
        back: Box::new(back.clone()),
    };
    let current = here(page);
    let parent_name = card::parent_crumb_name(ctx, back).await?;

    let mut ui = screen_heading_names(
        &current,
        "Отдел",
        parent_name.as_deref(),
        Some(&clip(&item.title, 30)),
        None,
    );

    for cat in &categories[start..end] {
        let mark = if item.category_id == Some(cat.id) {
            "✓ "
        } else {
            ""
        };
        ui = ui.row(vec![button(
            format!("{mark}{}", clip(&cat.name, 34)),
            Action::ItemSetCategory {
                item_id,
                version: item.version,
                category_id: Some(cat.id),
                back: back.clone(),
            },
        )]);
    }

    let ui = pager(ui, page, pages, here);
    let clear_mark = if item.category_id.is_none() {
        "✓ "
    } else {
        ""
    };
    Ok(ui
        .row(vec![button(
            format!("{clear_mark}{}", ru::SHOPPING_CLEAR_CATEGORY_BUTTON),
            Action::ItemSetCategory {
                item_id,
                version: item.version,
                category_id: None,
                back: back.clone(),
            },
        )])
        .row(nav_row(&current, back.clone())))
}

// ---------------------------------------------------------------------
// Действия
// ---------------------------------------------------------------------

/// Выбрать личный режим сортировки списка покупок и сразу перерисовать список.
pub async fn set_mode(
    ctx: &mut Ctx<'_>,
    list_id: Uuid,
    from_lists: bool,
    mode: ShoppingSortMode,
) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let user_id = ctx.user()?.id;
    match lists::get_visible(&mut *ctx.conn, household_id, list_id).await {
        Ok(list) if list.kind == ListKind::Shopping => {}
        Ok(_) | Err(DomainError::NotFound) => {
            ctx.banner("Список уже недоступен.");
            return present_safe(ctx, list_back(from_lists)).await;
        }
        Err(error) => return Err(error.into()),
    }
    if let ShoppingSortMode::Store(store_id) = mode {
        match shopping::get_store(&mut *ctx.conn, household_id, store_id).await {
            Ok(_) => {}
            Err(DomainError::NotFound) => {
                ctx.banner("Магазин уже удалён.");
                return present_safe(
                    ctx,
                    Screen::ShoppingMode {
                        list_id,
                        from_lists,
                    },
                )
                .await;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let user = users::set_shopping_mode(
        &mut *ctx.conn,
        household_id,
        user_id,
        list_id,
        mode,
        ctx.now,
    )
    .await?;
    ctx.user = Some(user);
    present_safe(
        ctx,
        Screen::List {
            list_id,
            page: 0,
            edit: false,
            from_lists,
        },
    )
    .await
}

/// Сдвинуть отдел вверх или вниз в общем порядке household.
pub async fn move_category(
    ctx: &mut Ctx<'_>,
    category_id: Uuid,
    up: bool,
    back: Screen,
) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let categories = shopping::list_categories(&mut *ctx.conn, household_id).await?;
    let Some(idx) = categories.iter().position(|cat| cat.id == category_id) else {
        ctx.banner("Отдел уже удалён.");
        return present_safe(ctx, back).await;
    };

    let mut ids: Vec<Uuid> = categories.iter().map(|cat| cat.id).collect();
    let swapped = if up && idx > 0 {
        ids.swap(idx, idx - 1);
        true
    } else if !up && idx + 1 < ids.len() {
        ids.swap(idx, idx + 1);
        true
    } else {
        false
    };

    if swapped {
        match shopping::reorder_categories(&mut *ctx.conn, household_id, &ids, ctx.now).await {
            Ok(_) => {}
            Err(DomainError::Validation(_)) => {
                ctx.banner(super::CHANGED_STATE_MESSAGE);
            }
            Err(error) => return Err(error.into()),
        }
    }

    present_safe(
        ctx,
        Screen::ShoppingCategory {
            category_id,
            back: Box::new(back),
        },
    )
    .await
}

/// Удалить отдел после подтверждения.
pub async fn delete_category(
    ctx: &mut Ctx<'_>,
    category_id: Uuid,
    back: Screen,
) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    match shopping::delete_category(&mut *ctx.conn, household_id, category_id, ctx.now).await {
        Ok(()) => ctx.banner("Отдел удалён."),
        Err(DomainError::NotFound) => ctx.banner("Отдел уже удалён."),
        Err(error) => return Err(error.into()),
    }
    present_safe(ctx, back).await
}

/// Удалить магазин после подтверждения.
pub async fn delete_store(ctx: &mut Ctx<'_>, store_id: Uuid, back: Screen) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    match shopping::delete_store(&mut *ctx.conn, household_id, store_id).await {
        Ok(()) => ctx.banner("Магазин удалён."),
        Err(DomainError::NotFound) => ctx.banner("Магазин уже удалён."),
        Err(error) => return Err(error.into()),
    }
    present_safe(ctx, back).await
}

/// Выбрать отдел на экране порядка отделов магазина.
pub async fn store_order_select(
    ctx: &mut Ctx<'_>,
    store_id: Uuid,
    category_id: Uuid,
    page: u32,
    back: Screen,
) -> Result<(), Fail> {
    present_safe(
        ctx,
        Screen::ShoppingStoreOrder {
            store_id,
            selected_category_id: Some(category_id),
            page,
            back: Box::new(back),
        },
    )
    .await
}

/// Сдвинуть выбранный отдел вверх или вниз в порядке магазина.
pub async fn store_order_move(
    ctx: &mut Ctx<'_>,
    store_id: Uuid,
    category_id: Uuid,
    up: bool,
    page: u32,
    back: Screen,
) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let direction = if up {
        MoveDirection::Up
    } else {
        MoveDirection::Down
    };
    match shopping::move_category_in_store(
        &mut *ctx.conn,
        household_id,
        store_id,
        category_id,
        direction,
        ctx.now,
    )
    .await
    {
        Ok(store) => {
            let new_page = store
                .category_ids
                .iter()
                .position(|&id| id == category_id)
                .map_or(page, |idx| u32::try_from(idx / PAGE_SIZE).unwrap_or(page));
            present_safe(
                ctx,
                Screen::ShoppingStoreOrder {
                    store_id,
                    selected_category_id: Some(category_id),
                    page: new_page,
                    back: Box::new(back),
                },
            )
            .await
        }
        Err(DomainError::NotFound) => {
            ctx.banner("Магазин или отдел уже удалён.");
            present_safe(ctx, back).await
        }
        Err(error) => Err(error.into()),
    }
}

/// Быстро задать или снять отдел покупки с карточки.
pub async fn item_set_category(
    ctx: &mut Ctx<'_>,
    item_id: Uuid,
    version: i32,
    category_id: Option<Uuid>,
    back: Screen,
) -> Result<(), Fail> {
    let household = ctx.household()?.clone();
    let household_id = household.id;
    let actor = ctx.actor()?;
    let item = match items::get(&mut *ctx.conn, household_id, item_id).await {
        Ok(item) => item,
        Err(DomainError::NotFound) => {
            ctx.banner("Позиция уже удалена.");
            return present_safe(ctx, back).await;
        }
        Err(error) => return Err(error.into()),
    };
    let list = match lists::get_visible(&mut *ctx.conn, household_id, item.list_id).await {
        Ok(list) => list,
        Err(DomainError::NotFound) => {
            ctx.banner(super::CHANGED_STATE_MESSAGE);
            return present_safe(ctx, back).await;
        }
        Err(error) => return Err(error.into()),
    };
    if item.version != version || item.status != ItemStatus::Open || list.kind != ListKind::Shopping
    {
        ctx.banner(super::CHANGED_STATE_MESSAGE);
        return present_safe(ctx, back).await;
    }

    let patch = ItemPatch {
        category_id: category_id.map_or(Field::Null, Field::Value),
        ..ItemPatch::default()
    };

    match items::update(
        &mut *ctx.conn,
        household_id,
        &actor,
        item_id,
        version,
        patch,
        &household.timezone,
        ctx.now,
    )
    .await
    {
        Ok(_) => {
            if category_id.is_some() {
                ctx.banner("Отдел обновлён.");
            } else {
                ctx.banner("Категория снята.");
            }
            present_safe(ctx, back).await
        }
        Err(DomainError::Conflict { .. }) => {
            ctx.banner(super::CHANGED_STATE_MESSAGE);
            present_safe(ctx, back).await
        }
        Err(DomainError::NotFound) => {
            ctx.banner("Позиция уже удалена.");
            present_safe(ctx, back).await
        }
        Err(DomainError::Validation(_)) => {
            ctx.banner("Не получилось сменить отдел — возможно, он уже удалён.");
            present_safe(ctx, back).await
        }
        Err(error) => Err(error.into()),
    }
}

/// Обработать свободный текст на экране перестановки отделов магазина:
/// разбор не запускается, показывается баннер и перерисовывается текущий экран.
pub(super) async fn text_blocked(ctx: &mut Ctx<'_>, screen: Screen) -> Result<(), Fail> {
    ctx.banner(ru::SHOPPING_BLOCKED_BANNER);
    present_safe(ctx, screen).await
}
