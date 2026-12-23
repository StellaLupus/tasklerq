//! Экраны «📌 Виды» и конструктор расширенных фильтров (минимальная заглушка для 4.1;
//! полная реализация — в задаче 4.2).

use uuid::Uuid;

use crate::domain::search::{BuiltInPreset, FilterSpec};

use super::model::{FilterAct, FilterBuilder, Screen, Ui};
use super::screens::nav_row;
use super::{Ctx, Fail};

/// Экран «📌 Виды».
pub async fn index(_ctx: &mut Ctx<'_>, page: u32) -> Result<Ui, Fail> {
    let screen = Screen::Views { page };
    Ok(Ui::new()
        .heading(screen.trail("Виды", None))
        .row(nav_row(&screen, Screen::Menu)))
}

/// Экран встроенного пресета.
pub async fn built_in(_ctx: &mut Ctx<'_>, preset: BuiltInPreset, page: u32) -> Result<Ui, Fail> {
    let screen = Screen::BuiltInView { preset, page };
    Ok(Ui::new()
        .heading(screen.trail("Вид", None))
        .row(nav_row(&screen, Screen::Views { page: 0 })))
}

/// Экран сохранённого вида.
pub async fn saved(_ctx: &mut Ctx<'_>, view_id: Uuid, page: u32) -> Result<Ui, Fail> {
    let screen = Screen::SavedView { view_id, page };
    Ok(Ui::new()
        .heading(screen.trail("Вид", None))
        .row(nav_row(&screen, Screen::Views { page: 0 })))
}

/// Экран подтверждения удаления сохранённого вида.
pub async fn confirm_delete(_ctx: &mut Ctx<'_>, view_id: Uuid) -> Result<Ui, Fail> {
    let screen = Screen::ConfirmDeleteView { view_id };
    Ok(Ui::new()
        .heading(screen.trail("Удаление", None))
        .row(nav_row(&screen, Screen::SavedView { view_id, page: 0 })))
}

/// Отрисовка формы `Form::FilterBuilder`.
pub async fn builder_view(_ctx: &mut Ctx<'_>, builder: &FilterBuilder) -> Result<Ui, Fail> {
    Ok(Ui::new()
        .heading("Фильтры")
        .row(nav_row(&Screen::Form, builder.back.clone())))
}

/// Обработка текста в форме `Form::FilterBuilder`.
pub async fn builder_on_text(
    ctx: &mut Ctx<'_>,
    _builder: FilterBuilder,
    _text: &str,
) -> Result<(), Fail> {
    ctx.present(Screen::Form).await
}

/// Открыть конструктор фильтров.
pub async fn open_filter(
    ctx: &mut Ctx<'_>,
    _filter: FilterSpec,
    back: Screen,
    _editing_view_id: Option<Uuid>,
    _start_save: bool,
) -> Result<(), Fail> {
    ctx.present(back).await
}

/// Обработать действие внутри конструктора фильтров.
pub async fn on_filter_action(ctx: &mut Ctx<'_>, _act: FilterAct) -> Result<(), Fail> {
    ctx.present(Screen::Menu).await
}

/// Подтверждённое удаление сохранённого вида.
pub async fn delete_do(ctx: &mut Ctx<'_>, _view_id: Uuid) -> Result<(), Fail> {
    ctx.present(Screen::Views { page: 0 }).await
}
