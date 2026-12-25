//! Обработка текста и нажатий кнопок формы.

use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::models::{Item, List, ListKind};
use crate::domain::recurrence::Due;
use crate::domain::settings::{
    MAX_REMINDER_OFFSET_MINUTES, MAX_REMINDER_OFFSETS, MIN_LEAD_MINUTES, NotificationSettings,
    NotificationSettingsUpdate, ProfileUpdate, parse_hhmm,
};
use crate::domain::shopping::{MAX_SHOPPING_CATEGORIES, MAX_SHOPPING_NAME, MAX_SHOPPING_STORES};
use crate::storage::repositories::{items, lists, members, shopping, users};
use crate::telegram::ru;
use crate::telegram::views::{self};

use super::state::{apply_text, today};
use super::{clear, load, start_onboarding};
use crate::telegram::bot::model::{
    Form, FormAct, ItemDraft, ReminderOffsetTarget, Screen, ShoppingTextTarget, Step, TimeField,
};
use crate::telegram::bot::onboarding;
use crate::telegram::bot::settings::{self, ProfileUpdatePlan, ReleaseTrigger};
use crate::telegram::bot::shopping_manage;
use crate::telegram::bot::{Ctx, Fail};

use super::editor;

// ---------------------------------------------------------------------
// Текст
// ---------------------------------------------------------------------

/// Обработать текст при активной форме.
pub async fn on_text(ctx: &mut Ctx<'_>, form: Form, text: &str) -> Result<(), Fail> {
    match form {
        Form::Onboarding { name, claim_id } => onboarding::on_text(ctx, name, claim_id, text).await,
        Form::Editor(editor_form) => Box::pin(editor::on_text(ctx, editor_form, text)).await,
        Form::LegacyEdit => legacy_expired(ctx).await,
        Form::DueText {
            item_id,
            version,
            back,
        } => due_text(ctx, item_id, version, back, text).await,
        Form::Search => super::search(ctx, text, Screen::Form).await,
        Form::FilterBuilder(builder) => {
            crate::telegram::bot::views::builder_on_text(ctx, *builder, text).await
        }
        Form::BulkSelect(state) => crate::telegram::bot::bulk::on_text(ctx, *state).await,
        Form::Rename => rename(ctx, text).await,
        Form::DeleteHousehold => delete_household(ctx, text).await,
        Form::Lead { target } => Box::pin(set_lead(ctx, target, text)).await,
        Form::Time { field } => Box::pin(set_time(ctx, field, text)).await,
        Form::DraftTime { draft_id, index } => draft_time(ctx, draft_id, index, text).await,
        Form::DraftDue { draft_id, index } => draft_due(ctx, draft_id, index, text).await,
        Form::ShoppingText { target, back } => shopping_text(ctx, target, back, text).await,
    }
}

async fn shopping_text(
    ctx: &mut Ctx<'_>,
    target: ShoppingTextTarget,
    back: Screen,
    text: &str,
) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let is_category = matches!(
        target,
        ShoppingTextTarget::NewCategory | ShoppingTextTarget::RenameCategory(_)
    );
    let result = match target {
        ShoppingTextTarget::NewCategory => {
            shopping::create_category(&mut *ctx.conn, household_id, text, ctx.now)
                .await
                .map(|_| "Отдел создан.")
        }
        ShoppingTextTarget::RenameCategory(category_id) => {
            shopping::rename_category(&mut *ctx.conn, household_id, category_id, text, ctx.now)
                .await
                .map(|_| "Отдел переименован.")
        }
        ShoppingTextTarget::NewStore => {
            shopping::create_store(&mut *ctx.conn, household_id, text, ctx.now)
                .await
                .map(|_| "Магазин создан.")
        }
        ShoppingTextTarget::RenameStore(store_id) => {
            shopping::rename_store(&mut *ctx.conn, household_id, store_id, text, ctx.now)
                .await
                .map(|_| "Магазин переименован.")
        }
    };

    match result {
        Ok(banner) => {
            clear(ctx).await?;
            ctx.banner(banner);
            shopping_manage::present_safe(ctx, back).await
        }
        Err(DomainError::Validation(_)) => {
            ctx.banner(format!("Название — от 1 до {MAX_SHOPPING_NAME} символов."));
            ctx.present(Screen::Form).await
        }
        Err(DomainError::Conflict { message, .. }) => {
            let banner = if message.contains("more than") {
                if is_category {
                    format!("Нельзя создать больше {MAX_SHOPPING_CATEGORIES} отделов.")
                } else {
                    format!("Нельзя создать больше {MAX_SHOPPING_STORES} магазинов.")
                }
            } else if is_category {
                "Отдел с таким названием уже есть.".to_owned()
            } else {
                "Магазин с таким названием уже есть.".to_owned()
            };
            ctx.banner(banner);
            ctx.present(Screen::Form).await
        }
        Err(DomainError::NotFound) => {
            clear(ctx).await?;
            ctx.banner(if is_category {
                "Отдел уже удалён."
            } else {
                "Магазин уже удалён."
            });
            shopping_manage::present_safe(ctx, back).await
        }
        Err(error) => Err(error.into()),
    }
}

async fn legacy_expired(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    clear(ctx).await?;
    ctx.banner("Ваша правка устарела. Начнём заново?");
    if ctx.user.is_none() {
        return start_onboarding(ctx).await;
    }
    ctx.present(Screen::Menu).await
}

async fn rename(ctx: &mut Ctx<'_>, text: &str) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;
    let updated = users::update_profile(
        &mut *ctx.conn,
        household_id,
        &actor,
        ProfileUpdate {
            display_name: Some(text.to_owned()),
            ..ProfileUpdate::default()
        },
        ctx.now,
    )
    .await;
    match updated {
        Ok(user) => {
            ctx.user = Some(user);
            clear(ctx).await?;
            ctx.toast("Имя обновлено");
            ctx.present(Screen::Profile).await
        }
        Err(crate::domain::error::DomainError::Validation(_)) => {
            ctx.banner("Имя — от 1 до 64 символов.");
            ctx.present(Screen::Form).await
        }
        Err(error) => Err(error.into()),
    }
}

async fn set_lead(ctx: &mut Ctx<'_>, target: ReminderOffsetTarget, text: &str) -> Result<(), Fail> {
    let Some(minutes) = text.trim().parse::<u16>().ok() else {
        ctx.banner("Введите число минут, например 30.");
        return ctx.present(Screen::Form).await;
    };
    if !(MIN_LEAD_MINUTES..=MAX_REMINDER_OFFSET_MINUTES).contains(&minutes) {
        ctx.banner(format!(
            "Напоминание — от {MIN_LEAD_MINUTES} минут до 7 дней ({MAX_REMINDER_OFFSET_MINUTES} минут)."
        ));
        return ctx.present(Screen::Form).await;
    }

    let screen = Screen::ReminderOffsets { target };
    let result = settings::apply_profile_update_with(
        ctx,
        |fresh| {
            let current = NotificationSettings::from_settings(&fresh.settings);
            let update = match target {
                ReminderOffsetTarget::Tasks => {
                    let mut list = current.effective_task_offsets();
                    if list.contains(&minutes) {
                        return ProfileUpdatePlan::Noop {
                            toast: None,
                            banner: None,
                        };
                    }
                    if list.len() >= MAX_REMINDER_OFFSETS {
                        return ProfileUpdatePlan::Noop {
                            toast: None,
                            banner: Some("Сначала уберите одно из трёх смещений."),
                        };
                    }
                    list.push(minutes);
                    NotificationSettingsUpdate {
                        task_reminder_offsets: Some(list),
                        ..NotificationSettingsUpdate::default()
                    }
                }
                ReminderOffsetTarget::Events => {
                    let mut list = current.event_reminder_offsets.clone();
                    if list.contains(&minutes) {
                        return ProfileUpdatePlan::Noop {
                            toast: None,
                            banner: None,
                        };
                    }
                    if list.len() >= MAX_REMINDER_OFFSETS {
                        return ProfileUpdatePlan::Noop {
                            toast: None,
                            banner: Some("Сначала уберите одно из трёх смещений."),
                        };
                    }
                    list.push(minutes);
                    NotificationSettingsUpdate {
                        event_reminder_offsets: Some(list),
                        ..NotificationSettingsUpdate::default()
                    }
                }
            };
            ProfileUpdatePlan::Apply(Box::new(ProfileUpdate {
                notifications: Some(update),
                ..ProfileUpdate::default()
            }))
        },
        screen,
        None,
        None,
        true,
    )
    .await?;
    if result.is_err() {
        ctx.banner(format!(
            "Напоминание — от {MIN_LEAD_MINUTES} минут до 7 дней ({MAX_REMINDER_OFFSET_MINUTES} минут)."
        ));
        return ctx.present(Screen::Form).await;
    }
    Ok(())
}

async fn set_time(ctx: &mut Ctx<'_>, field: TimeField, text: &str) -> Result<(), Fail> {
    let value = text.trim();

    // Домен проверяет и формат, и несовпадение границ тихих часов.
    let result = settings::apply_profile_update(
        ctx,
        ProfileUpdate {
            notifications: Some(field.update(value)),
            ..ProfileUpdate::default()
        },
        field.back_screen(),
        field.trigger(),
        None,
        true,
    )
    .await?;
    if result.is_err() {
        ctx.banner(time_error(field, value));
        return ctx.present(Screen::Form).await;
    }
    Ok(())
}

impl TimeField {
    /// Обновление настройки, меняющее только это поле.
    fn update(self, value: &str) -> NotificationSettingsUpdate {
        let mut update = NotificationSettingsUpdate::default();
        let time = Some(value.to_owned());
        match self {
            Self::Digest => update.digest_time = time,
            Self::EveningDigest => update.evening_digest_time = time,
            Self::AllDay => update.all_day_time = time,
            Self::AllDayEve => update.all_day_eve_time = time,
            Self::QuietStart => update.quiet_start = time,
            Self::QuietEnd => update.quiet_end = time,
        }
        update
    }

    /// Владеющий подэкран настроек уведомлений.
    fn back_screen(self) -> Screen {
        match self {
            Self::AllDay | Self::AllDayEve => Screen::ReminderSettings,
            Self::Digest | Self::EveningDigest => Screen::DigestSettings,
            Self::QuietStart | Self::QuietEnd => Screen::QuietSettings,
        }
    }

    /// Правка границ тихих часов может сделать текущий момент не тихим: тогда
    /// отложенные уведомления выпускаются сразу.
    fn trigger(self) -> Option<ReleaseTrigger> {
        matches!(self, Self::QuietStart | Self::QuietEnd).then_some(ReleaseTrigger::Boundaries)
    }
}

/// Текст ошибки ввода времени.
fn time_error(field: TimeField, value: &str) -> &'static str {
    match field {
        TimeField::QuietStart | TimeField::QuietEnd if parse_hhmm(value, "time").is_ok() => {
            "Начало и конец тихих часов не должны совпадать."
        }
        _ => "Введите время в формате HH:MM, например 08:30.",
    }
}

/// Время из ответа на вопрос о времени: строго `HH:MM`, как ввод настроек.
async fn draft_time(
    ctx: &mut Ctx<'_>,
    draft_id: Uuid,
    index: usize,
    text: &str,
) -> Result<(), Fail> {
    let time = match parse_hhmm(text.trim(), "time") {
        Ok(time) => time,
        Err(_) => {
            ctx.banner("Введите время в формате HH:MM, например 08:30.");
            return ctx.present(Screen::Form).await;
        }
    };
    match crate::telegram::bot::capture::due_time(ctx, draft_id, index, time).await {
        // Ответ уже показал карточку черновика: второй отрисовки не нужно.
        Ok(()) => clear(ctx).await,
        Err(Fail::User(message)) => {
            // Вопрос больше не актуален: закрываем форму, чтобы следующий текст
            // не был снова принят за время.
            clear(ctx).await?;
            ctx.banner(message);
            ctx.present(Screen::Draft { draft_id }).await
        }
        Err(error) => Err(error),
    }
}

/// Дата начала из экрана выбора даты для события без редактора элемента.
async fn draft_due(
    ctx: &mut Ctx<'_>,
    draft_id: Uuid,
    index: usize,
    text: &str,
) -> Result<(), Fail> {
    let today = today(ctx);
    let now_time = ctx.now.with_timezone(&ctx.tz).time();
    let Some(parsed) = ru::parse_due(text.trim(), today) else {
        ctx.banner(format!("Не понял срок. {}", ru::DUE_HINT));
        return ctx.present(Screen::Form).await;
    };
    let date = parsed.date.unwrap_or(today);
    if date < today {
        ctx.banner("Дата уже прошла.");
        return ctx.present(Screen::Form).await;
    }
    if date == today && parsed.time.is_some_and(|time| time < now_time) {
        ctx.banner("Это время сегодня уже прошло.");
        return ctx.present(Screen::Form).await;
    }
    match crate::telegram::bot::capture::due_text(ctx, draft_id, index, date, parsed.time).await {
        Ok(()) => clear(ctx).await,
        Err(Fail::User(message)) => {
            clear(ctx).await?;
            ctx.banner(message);
            ctx.present(Screen::Draft { draft_id }).await
        }
        Err(error) => Err(error),
    }
}

async fn delete_household(ctx: &mut Ctx<'_>, text: &str) -> Result<(), Fail> {
    let household = ctx.household()?.clone();
    let actor = ctx.actor()?;
    if text.trim() != household.name {
        ctx.banner("Название не совпало. Введите его точно или нажмите «Отмена».");
        return ctx.present(Screen::Form).await;
    }
    let change =
        members::delete_household(&mut *ctx.conn, household.id, &actor, text.trim(), ctx.now)
            .await?;
    ctx.deliver_notices(&change).await?;
    clear(ctx).await?;
    ctx.user = None;
    ctx.household = None;
    views::set(
        &mut *ctx.conn,
        ctx.chat_id,
        "menu",
        &serde_json::json!({"t": "menu"}),
        ctx.now,
    )
    .await?;
    ctx.say("Пространство удалено. Данные будут стёрты через 30 дней. Чтобы начать заново, отправьте /start.")
        .await
}

async fn due_text(
    ctx: &mut Ctx<'_>,
    item_id: Uuid,
    version: i32,
    back: Screen,
    text: &str,
) -> Result<(), Fail> {
    let (item, mut draft) = load_item_draft(ctx, item_id).await?;
    let household_id = ctx.household()?.id;
    let list = lists::get(&mut *ctx.conn, household_id, item.list_id).await?;
    let today = today(ctx);
    let now_time = ctx.now.with_timezone(&ctx.tz).time();
    if let Err(message) = apply_text(Step::DueText, &mut draft, text, today, now_time) {
        ctx.banner(message);
        return ctx.present(Screen::Form).await;
    }
    if list.kind == ListKind::Events {
        // Быстрый срок события сохраняет вид начала: иначе конец остался бы
        // другого вида, и домен отверг бы запись.
        match (item.due_at, draft.time) {
            (Some(at), None) => draft.time = Some(at.with_timezone(&ctx.tz).time()),
            (None, Some(_)) => {
                ctx.banner("У события без времени начало задаётся датой.".to_owned());
                return ctx.present(Screen::Form).await;
            }
            _ => {}
        }
    }
    let (due_at, due_date) = draft.due(ctx.tz)?;
    let due = match (due_at, due_date) {
        (Some(at), _) => Due::Timed(at),
        (None, Some(date)) => Due::AllDay(date),
        (None, None) => return Err(Fail::User(format!("Не понял срок. {}", ru::DUE_HINT))),
    };
    clear(ctx).await?;
    crate::telegram::bot::card::apply_due(ctx, item_id, version, due, back).await
}

pub(super) async fn load_item_draft(
    ctx: &mut Ctx<'_>,
    item_id: Uuid,
) -> Result<(Item, ItemDraft), Fail> {
    let household_id = ctx.household()?.id;
    let item = items::get(&mut *ctx.conn, household_id, item_id).await?;
    let draft = ItemDraft::from_item(&item, ctx.tz);
    Ok((item, draft))
}

// ---------------------------------------------------------------------
// Кнопки
// ---------------------------------------------------------------------

/// Обработать кнопку формы.
pub async fn on_action(ctx: &mut Ctx<'_>, act: FormAct) -> Result<(), Fail> {
    let Some(form) = load(ctx).await? else {
        return super::expired(ctx).await;
    };
    match form {
        Form::Editor(editor_form) => Box::pin(editor::on_action(ctx, editor_form, act)).await,
        Form::LegacyEdit => legacy_expired(ctx).await,
        Form::DueText { item_id, back, .. } => {
            clear(ctx).await?;
            ctx.present(Screen::Item {
                item_id,
                back: Box::new(back),
                completion_id: None,
            })
            .await
        }
        Form::DraftTime { draft_id, .. } | Form::DraftDue { draft_id, .. } => {
            clear(ctx).await?;
            ctx.present(Screen::Draft { draft_id }).await
        }
        Form::FilterBuilder(builder) => {
            clear(ctx).await?;
            ctx.present(builder.back).await
        }
        Form::BulkSelect(state) => {
            clear(ctx).await?;
            let safe_back = crate::telegram::bot::bulk::resolve_safe_back(ctx, &state.back).await?;
            ctx.present(safe_back).await
        }
        Form::ShoppingText { back, .. } => {
            clear(ctx).await?;
            shopping_manage::present_safe(ctx, back).await
        }
        Form::Onboarding { .. }
        | Form::Search
        | Form::Rename
        | Form::DeleteHousehold
        | Form::Lead { .. }
        | Form::Time { .. } => {
            // У остальных форм одна кнопка — отмена.
            clear(ctx).await?;
            let back = match form {
                Form::Rename => Screen::Profile,
                Form::DeleteHousehold => Screen::Danger,
                Form::Lead { target } => Screen::ReminderOffsets { target },
                Form::Time { field } => field.back_screen(),
                _ => Screen::Menu,
            };
            if ctx.user.is_none() {
                return start_onboarding(ctx).await;
            }
            ctx.present(back).await
        }
    }
}

pub(super) async fn find_duplicate(
    ctx: &mut Ctx<'_>,
    list: &List,
    title: &str,
) -> Result<Option<crate::telegram::bot::model::Duplicate>, Fail> {
    let existing = items::list_by_list(&mut *ctx.conn, list.household_id, list.id).await?;
    Ok(crate::telegram::bot::model::Duplicate::find(
        &existing, title,
    ))
}
