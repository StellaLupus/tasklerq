//! Формы бота: единый редактор элемента, поиск и ввод значений настроек.
//!
//! Состояние формы лежит в `conversation_states` (одна форма на чат, 15
//! минут). Редактор копит поля в черновике и сохраняет их одной операцией:
//! для нового элемента создаёт его, для существующего применяет изменения, для
//! пункта черновика LLM переписывает сам пункт.

use uuid::Uuid;

use crate::domain::first_contact::{FirstContact, classify};
use crate::domain::models::{List, ListKind};
use crate::domain::validation::{MAX_TITLE, sanitize};
use crate::storage::repositories::{admin_accounts, households, items, lists};
use crate::telegram::views::{self, Lookup};

use super::model::{
    Editor, EditorTarget, FirstContactScreen, Form, ItemDraft, ItemSnapshot, Screen,
    ShoppingTextTarget, Step, TimeField,
};
use super::{Ctx, Fail};

mod actions;
mod editor;
mod state;
mod view;

pub use actions::{on_action, on_text};
pub use editor::screen as editor_screen;
pub use view::view;

pub(super) use crate::domain::search::MAX_QUERY;
pub(super) use crate::domain::validation::MAX_INPUT_QUANTITY;

// ---------------------------------------------------------------------
// Хранение формы
// ---------------------------------------------------------------------

async fn put(ctx: &mut Ctx<'_>, form: &Form) -> Result<(), Fail> {
    let data = super::to_json(form)?;
    views::put_conversation(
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

async fn clear(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    views::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
    Ok(())
}

/// Загрузить активную форму отправителя.
async fn load(ctx: &mut Ctx<'_>) -> Result<Option<Form>, Fail> {
    match views::conversation(&mut *ctx.conn, ctx.chat_id, ctx.now).await? {
        Lookup::Active(conversation) if conversation.telegram_user_id == ctx.sender.id => {
            Ok(parse(conversation.data))
        }
        _ => Ok(None),
    }
}

/// Разобрать состояние формы.
///
/// Сохранённый JSON прежних форм (`{"form":"create", …}`, `{"form":"edit", …}`)
/// больше не разбирается в `Editor`: он превращается в [`Form::LegacyEdit`], и
/// бот сообщает, что правка устарела.
pub(super) fn parse(data: serde_json::Value) -> Option<Form> {
    match serde_json::from_value::<Form>(data.clone()) {
        Ok(form) => Some(form),
        Err(_)
            if matches!(
                data.get("form").and_then(|form| form.as_str()),
                Some("create" | "edit")
            ) =>
        {
            Some(Form::LegacyEdit)
        }
        Err(_) => None,
    }
}

/// Показать, что активная форма истекла.
///
/// У редактора есть кнопка возврата на карточку; остальные формы, как и
/// раньше, ведут в меню.
pub(super) async fn expired(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    let screen = views::get(&mut *ctx.conn, ctx.chat_id)
        .await?
        .and_then(|view| serde_json::from_value::<Screen>(view.state).ok());
    clear(ctx).await?;
    if let Some(Screen::Editor { item_id, back }) = screen {
        ctx.banner("Ваша правка устарела. Начнём заново?");
        return ctx.present(Screen::Editor { item_id, back }).await;
    }
    ctx.banner("Форма устарела. Начнём заново?");
    if ctx.user.is_none() {
        start_onboarding(ctx).await
    } else {
        ctx.present(Screen::Menu).await
    }
}

/// Открыта ли у отправителя форма онбординга.
pub(super) async fn onboarding_is_open(ctx: &mut Ctx<'_>) -> Result<bool, Fail> {
    Ok(matches!(load(ctx).await?, Some(Form::Onboarding { .. })))
}

async fn open(ctx: &mut Ctx<'_>, form: Form) -> Result<(), Fail> {
    put(ctx, &form).await?;
    ctx.present(Screen::Form).await
}

// ---------------------------------------------------------------------
// Входы в формы
// ---------------------------------------------------------------------

/// Открыть единый редактор, уже собранный вызывающей стороной.
pub async fn open_editor(ctx: &mut Ctx<'_>, editor: Editor) -> Result<(), Fail> {
    editor::show(ctx, editor).await
}

/// Начать создание элемента через единый редактор.
///
/// Из списка тип и список уже известны; из меню берётся список по умолчанию
/// (или первый список этого типа). Поле «Название» открывается сразу.
pub async fn start_new_editor(
    ctx: &mut Ctx<'_>,
    list_id: Option<Uuid>,
    kind: ListKind,
    back: Option<Screen>,
) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let list = match list_id {
        Some(list_id) => lists::get_visible(&mut *ctx.conn, household_id, list_id).await?,
        None => {
            let candidates = lists_of_kind(ctx, kind).await?;
            candidates
                .iter()
                .find(|list| list.is_default)
                .or_else(|| candidates.first())
                .cloned()
                .ok_or_else(|| Fail::User("Нет списка для сохранения.".into()))?
        }
    };
    let editor = Editor {
        target: EditorTarget::New {
            kind: list.kind,
            back: back.unwrap_or(Screen::Menu),
        },
        draft: ItemDraft::default(),
        touched: std::collections::BTreeSet::new(),
        field: Some(Step::Title),
        field_back: None,
        field_backup: None,
        list_id: list.id,
        error: None,
        conflict: None,
        conflict_seen: None,
        duplicate: None,
        category_page: 0,
    };
    editor::show(ctx, editor).await
}

/// Свободный текст без формы: редактор нового элемента с готовым названием.
pub async fn quick_add(ctx: &mut Ctx<'_>, text: &str) -> Result<(), Fail> {
    quick_add_in_list(ctx, text, None).await
}

/// Свободный текст без формы: редактор нового элемента в выбранном списке.
/// Исчезнувший список заменяется обычным списком задач по умолчанию.
pub async fn quick_add_in_list(
    ctx: &mut Ctx<'_>,
    text: &str,
    list_id: Option<Uuid>,
) -> Result<(), Fail> {
    let cleaned = sanitize(text);
    let text = cleaned.trim();
    let household_id = ctx.household()?.id;
    if text.chars().count() > MAX_TITLE {
        ctx.banner(format!(
            "Название слишком длинное: не больше {MAX_TITLE} символов."
        ));
        return ctx.present(Screen::Menu).await;
    }
    let list = match list_id {
        Some(list_id) => match lists::get_visible(&mut *ctx.conn, household_id, list_id).await {
            Ok(list) if list.kind == ListKind::Tasks => list,
            Ok(_) | Err(crate::domain::error::DomainError::NotFound) => {
                default_tasks_list(ctx).await?
            }
            Err(error) => return Err(error.into()),
        },
        None => default_tasks_list(ctx).await?,
    };

    let editor = Editor {
        target: EditorTarget::New {
            kind: list.kind,
            back: Screen::Menu,
        },
        draft: ItemDraft {
            title: text.to_owned(),
            ..ItemDraft::default()
        },
        touched: std::collections::BTreeSet::new(),
        field: None,
        field_back: None,
        field_backup: None,
        list_id: list.id,
        error: None,
        conflict: None,
        conflict_seen: None,
        duplicate: None,
        category_page: 0,
    };
    editor::show(ctx, editor).await
}

async fn default_tasks_list(ctx: &mut Ctx<'_>) -> Result<List, Fail> {
    let household_id = ctx.household()?.id;
    let all = lists::list(&mut *ctx.conn, household_id).await?;
    all.iter()
        .filter(|list| list.kind == ListKind::Tasks && !list.is_archived)
        .find(|list| list.is_default)
        .or_else(|| {
            all.iter()
                .find(|list| list.kind == ListKind::Tasks && !list.is_archived)
        })
        .cloned()
        .ok_or_else(|| Fail::User("Нет списка задач для сохранения.".into()))
}

/// Показать результаты нового поиска. `on_error` — экран, на котором остаётся
/// пользователь, если запрос невалиден.
pub async fn search(ctx: &mut Ctx<'_>, text: &str, on_error: Screen) -> Result<(), Fail> {
    if text.contains('\0') {
        ctx.banner("Запрос содержит недопустимый символ.");
        return ctx.present(on_error).await;
    }
    if text.chars().count() > MAX_QUERY {
        ctx.banner(format!(
            "Запрос слишком длинный: не больше {MAX_QUERY} символов."
        ));
        return ctx.present(on_error).await;
    }
    let (status, filter) = match on_error {
        Screen::Results { status, filter, .. } => {
            let next_filter = filter
                .map(|spec| Box::new(super::model::results_filter(text, status, Some(&spec))));
            (status, next_filter)
        }
        _ => (super::model::StatusFilter::Open, None),
    };
    clear(ctx).await?;
    ctx.present(Screen::Results {
        query: text.to_owned(),
        status,
        page: 0,
        filter,
    })
    .await
}

/// Открыть единый редактор существующего элемента.
pub async fn start_editor(ctx: &mut Ctx<'_>, item_id: Uuid, back: Screen) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let item = items::get(&mut *ctx.conn, household_id, item_id).await?;
    let draft = ItemDraft::from_item(&item, ctx.tz);
    let editor = Editor {
        target: EditorTarget::Item {
            item_id,
            base: Box::new(ItemSnapshot::from_item(&item)),
            back,
        },
        draft,
        touched: std::collections::BTreeSet::new(),
        field: None,
        field_back: None,
        field_backup: None,
        list_id: item.list_id,
        error: None,
        conflict: None,
        conflict_seen: None,
        duplicate: None,
        category_page: 0,
    };
    editor::show(ctx, editor).await
}

/// Начать ввод даты и времени для быстрого срока.
pub async fn start_due_text(
    ctx: &mut Ctx<'_>,
    item_id: Uuid,
    version: i32,
    back: Screen,
) -> Result<(), Fail> {
    if !super::card::due_editable_item(ctx, item_id).await? {
        return ctx
            .present(Screen::Item {
                item_id,
                back: Box::new(back),
                completion_id: None,
            })
            .await;
    }
    let household_id = ctx.household()?.id;
    items::get(&mut *ctx.conn, household_id, item_id).await?;
    open(
        ctx,
        Form::DueText {
            item_id,
            version,
            back,
        },
    )
    .await
}

/// Начать ввод поискового запроса.
pub async fn start_search(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    ctx.user()?;
    open(ctx, Form::Search).await
}

/// Начать ввод нового имени.
pub async fn start_rename(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    ctx.user()?;
    open(ctx, Form::Rename).await
}

/// Начать подтверждение удаления household.
pub async fn start_delete_household(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    ctx.require_owner()?;
    open(ctx, Form::DeleteHousehold).await
}

/// Начать ввод своего времени напоминания.
pub async fn start_lead(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    ctx.user()?;
    open(ctx, Form::Lead).await
}

/// Начать ввод времени настройки уведомлений.
pub async fn start_time(ctx: &mut Ctx<'_>, field: TimeField) -> Result<(), Fail> {
    ctx.user()?;
    open(ctx, Form::Time { field }).await
}

/// Начать ввод времени в ответ на уточнение в черновике.
pub async fn start_draft_time(ctx: &mut Ctx<'_>, draft_id: Uuid, index: usize) -> Result<(), Fail> {
    ctx.user()?;
    open(ctx, Form::DraftTime { draft_id, index }).await
}

/// Начать выбор даты для уточнения в черновике без формы правки элемента.
pub async fn start_draft_due(ctx: &mut Ctx<'_>, draft_id: Uuid, index: usize) -> Result<(), Fail> {
    ctx.user()?;
    open(ctx, Form::DraftDue { draft_id, index }).await
}

/// Начать ввод названия отдела или магазина покупок.
pub async fn start_shopping_text(
    ctx: &mut Ctx<'_>,
    target: ShoppingTextTarget,
    back: Screen,
) -> Result<(), Fail> {
    ctx.user()?;
    open(ctx, Form::ShoppingText { target, back }).await
}

/// Начать первый контакт: онбординг или информационный экран.
///
/// Классификатор решает по состоянию инсталляции, режиму размещения и
/// `bootstrap_owner`. В неонбординговых исходах незавершённая форма
/// онбординга закрывается, а форма не открывается.
///
/// Если отправитель уже стал участником, пока форма была открыта
/// (`admin user add` или `admin household create --owner-telegram-id`), форма
/// закрывается, а вместо неё показывается меню.
///
/// [`FirstContact::ClaimOwner`] — не экран, а назначение владельца: так
/// `BOOTSTRAP_OWNER_TELEGRAM_ID` получает household без владельца. Если
/// состояние изменилось между классификацией и записью, проход повторяется.
pub async fn start_onboarding(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    if ctx.user.is_some() {
        if matches!(load(ctx).await?, Some(Form::Onboarding { .. })) {
            clear(ctx).await?;
            // Онбординг завершён: отправитель стал участником, пока форма была
            // открыта. Первый экран участника получает носитель и вне `/start`
            // (например, выбор часового пояса кнопкой).
            ctx.carrier_pending = true;
        }
        return ctx.present(Screen::Menu).await;
    }

    for _ in 0..2 {
        let installation = households::installation(&mut *ctx.conn).await?;
        let admin_exists = admin_accounts::exists(&mut *ctx.conn).await?;
        let contact = classify(
            ctx.tenancy.mode,
            ctx.tenancy.bootstrap_owner,
            ctx.sender.id,
            installation,
            None,
            admin_exists,
        );
        if let FirstContact::ClaimOwner(household_id) = contact {
            if super::onboarding::claim_existing_owner(ctx, household_id, None).await? {
                return Ok(());
            }
            continue;
        }
        let Some(screen) = FirstContactScreen::from_contact(contact) else {
            return open_onboarding(ctx, None).await;
        };
        if matches!(load(ctx).await?, Some(Form::Onboarding { .. })) {
            clear(ctx).await?;
        }
        return ctx.present(Screen::FirstContact(screen)).await;
    }

    // Состояние продолжает меняться под нами: показать безопасный экран без
    // онбординга на существующем household.
    if matches!(load(ctx).await?, Some(Form::Onboarding { .. })) {
        clear(ctx).await?;
    }
    ctx.present(Screen::FirstContact(FirstContactScreen::NotConfigured))
        .await
}

/// Открыть форму онбординга, сохранив код claim, если он есть.
pub async fn open_onboarding(ctx: &mut Ctx<'_>, claim_id: Option<Uuid>) -> Result<(), Fail> {
    open(
        ctx,
        Form::Onboarding {
            name: None,
            claim_id,
        },
    )
    .await
}

/// Сохранить состояние онбординга.
pub async fn put_onboarding(
    ctx: &mut Ctx<'_>,
    name: Option<String>,
    claim_id: Option<Uuid>,
) -> Result<(), Fail> {
    put(ctx, &Form::Onboarding { name, claim_id }).await
}

/// Завершить форму.
pub async fn finish(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    clear(ctx).await
}

async fn lists_of_kind(ctx: &mut Ctx<'_>, kind: ListKind) -> Result<Vec<List>, Fail> {
    let household_id = ctx.household()?.id;
    Ok(lists::list(&mut *ctx.conn, household_id)
        .await?
        .into_iter()
        .filter(|list| {
            !list.is_archived
                && match kind {
                    ListKind::Tasks | ListKind::Events => list.kind == kind,
                    _ => !matches!(list.kind, ListKind::Tasks | ListKind::Events),
                }
        })
        .collect())
}
