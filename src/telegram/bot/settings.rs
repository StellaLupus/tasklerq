//! Настройки, участники, приглашения и журнал.

use serde_json::Value;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::identity::{AuditEvent, AuditEventType};
use crate::domain::models::{Actor, ActorType, Household, User, UserRole};
use crate::domain::settings::{
    DigestScope, NotificationSettings, NotificationSettingsUpdate, ProfileUpdate,
    SUGGESTED_TIMEZONES, validate_timezone,
};
use crate::jobs::{batch, delivery, quiet};
use crate::storage::repositories::{audit, invites, members, tokens, users};
use crate::telegram::callbacks::Scope;
use crate::telegram::outbox::{self, Outgoing};
use crate::telegram::rich::{Span, button, escape};
use crate::telegram::ru;

use super::model::{Action, PAGE_SIZE, Screen, Setting, TimeField, Ui, screen_heading};
use super::screens::{back_button, clip, nav_row, page_bounds, pager};
use super::{Ctx, Fail, delete_dedupe_key, display_timezone, issue_and_render};

/// Сколько живёт сообщение с открытым токеном: час после доставки.
const SECRET_MESSAGE_TTL: u32 = 60 * 60;

fn on_off(value: bool) -> &'static str {
    if value { "вкл" } else { "выкл" }
}

/// Часовой пояс пользователя с пометкой, если выбран пояс пространства.
fn zone_label(user: &User, household: &Household) -> String {
    match user.timezone.as_deref() {
        Some(zone) => zone.to_owned(),
        None => format!("{} (как в пространстве)", household.timezone),
    }
}

/// Какая правка тихих часов запускает ручной выпуск отложенных.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReleaseTrigger {
    /// Тихие часы выключены.
    Disabled,
    /// Изменено начало или конец интервала.
    Boundaries,
    /// Изменён часовой пояс.
    Timezone,
}

/// Баннер над экраном настроек после ручного выпуска.
fn release_banner(
    trigger: ReleaseTrigger,
    settings: &NotificationSettings,
    count: usize,
) -> String {
    let reason = match (settings.quiet_hours_enabled, trigger) {
        (false, _) => "Тихие часы выключены.".to_owned(),
        (true, ReleaseTrigger::Timezone) => "Часовой пояс обновлён.".to_owned(),
        (true, _) => format!(
            "Тихие часы: {}–{}.",
            settings.quiet_start, settings.quiet_end
        ),
    };
    let count = i64::try_from(count).unwrap_or(i64::MAX);
    format!(
        "{reason} Накопилось {count} {} — ниже",
        ru::plural(count, "уведомление", "уведомления", "уведомлений")
    )
}

/// Показать экран после правки настроек и, если сейчас уже не тихо, сразу
/// выпустить отложенные тихими часами уведомления.
///
/// Всё выполняется в транзакции обработчика: сохранение настройки, экран и
/// выпуск фиксируются вместе. Блокировка получателя ожидающая: планировщик
/// держит её только на время одной транзакции тика, поэтому после коммита
/// записи уже `sent` и дубля не будет.
pub(super) async fn finish_settings_change(
    ctx: &mut Ctx<'_>,
    user: User,
    screen: Screen,
    trigger: Option<ReleaseTrigger>,
) -> Result<(), Fail> {
    ctx.user = Some(user);
    let Some(trigger) = trigger else {
        return ctx.present(screen).await;
    };

    let user = ctx.user()?;
    let user_id = user.id;
    let settings = NotificationSettings::from_settings(&user.settings);

    delivery::recipient_lock(&mut *ctx.conn, user_id).await?;

    if let Some(end) = quiet::quiet_end_at(ctx.now, ctx.tz, &settings) {
        // По новым настройкам сейчас всё ещё тихо: не выпускаем, но переносим
        // отложенные на конец нового интервала; snooze — не раньше своего срока.
        batch::postpone_deferred_for_user(&mut *ctx.conn, user_id, end, ctx.now).await?;
        return ctx.present(screen).await;
    }

    let release = batch::prepare_release(&mut *ctx.conn, user_id, ctx.now).await?;
    if !release.is_empty() {
        ctx.banner(release_banner(trigger, &settings, release.notifications()));
    }
    ctx.present(screen).await?;
    batch::commit_release(&mut *ctx.conn, release, ctx.now).await?;
    Ok(())
}

/// Собрать экран раздела «Настройки».
pub async fn view(ctx: &mut Ctx<'_>, screen: &Screen) -> Result<Ui, Fail> {
    match screen {
        Screen::Settings => settings(ctx),
        Screen::Profile => profile(ctx),
        Screen::Danger => danger(ctx),
        Screen::Notifications => notifications(ctx),
        Screen::LeadTime => lead_time(ctx),
        Screen::Timezones => Ok(timezones()),
        Screen::Family => family(ctx).await,
        Screen::Integrations { page } => integrations(ctx, *page).await,
        Screen::ConfirmRevokeToken { token_id } => confirm_revoke(ctx, *token_id).await,
        Screen::Member { user_id } => member(ctx, *user_id).await,
        Screen::Invites => invites_screen(ctx).await,
        Screen::InviteCreated { invite_id, code } => {
            let link = invites::deep_link(ctx.bot_username, code);
            let screen = Screen::InviteCreated {
                invite_id: *invite_id,
                code: code.clone(),
            };
            Ok(Ui::new()
                .heading(screen.trail("Приглашение создано", None))
                .text(format!("Действует {}.", ru::hours(invites::TTL_HOURS)))
                .spans(vec![Span::Code(link)])
                .text("Отправьте ссылку тому, кого хотите пригласить. Повторно показать её нельзя.")
                .row({
                    let mut row = nav_row(&screen, Screen::Invites);
                    row.push(back_button("👥 К участникам", Screen::Family));
                    row
                }))
        }
        Screen::Journal { page } => journal(ctx, *page).await,
        Screen::ConfirmRemove { user_id } => confirm_remove(ctx, *user_id).await,
        Screen::ConfirmTransfer { user_id } => confirm_transfer(ctx, *user_id).await,
        Screen::ConfirmLeave => Ok(Ui::new()
            .heading(Screen::ConfirmLeave.trail("Выйти из пространства?", None))
            .text("Назначенные на вас задачи останутся без исполнителя. Вернуться можно только по новому приглашению.")
            .row({
                let mut row = vec![button("🚪 Да, выйти", Action::Leave)];
                row.extend(nav_row(&Screen::ConfirmLeave, Screen::Danger));
                row
            })),
        _ => Ok(Ui::new()),
    }
}

fn settings(ctx: &Ctx<'_>) -> Result<Ui, Fail> {
    let user = ctx.user()?;
    let household = ctx.household()?;
    let zone = zone_label(user, household);
    let role = if user.role == UserRole::Owner {
        "владелец"
    } else {
        "участник"
    };

    let mut ui = Ui::new()
        .heading(Screen::Settings.trail("Настройки", None))
        .text(format!("👤 {}", user.display_name))
        .text(format!("🌍 Часовой пояс: {zone}"))
        .text(format!("Роль: {role}"))
        .row(vec![
            back_button("👤 Профиль", Screen::Profile),
            back_button("🔔 Уведомления", Screen::Notifications),
        ])
        .row(vec![back_button(
            ru::SHOPPING_MANAGE_BUTTON,
            Screen::ShoppingManage {
                back: Box::new(Screen::Settings),
            },
        )])
        .row(vec![back_button("⚠️ Опасное", Screen::Danger)]);

    if user.role == UserRole::Owner {
        ui = ui.row(vec![
            back_button("👥 Семья", Screen::Family),
            back_button("📜 Журнал", Screen::Journal { page: 0 }),
            back_button("🔌 Интеграции", Screen::Integrations { page: 0 }),
        ]);
    }
    Ok(ui.row(nav_row(&Screen::Settings, Screen::Menu)))
}

fn profile(ctx: &Ctx<'_>) -> Result<Ui, Fail> {
    let user = ctx.user()?;
    let household = ctx.household()?;
    let zone = zone_label(user, household);
    Ok(Ui::new()
        .heading(Screen::Profile.trail("Профиль", None))
        .text(format!("👤 {}", user.display_name))
        .text(format!("🌍 Часовой пояс: {zone}"))
        .row(vec![
            button("✏️ Имя", Action::RenameStart),
            back_button("🌍 Часовой пояс", Screen::Timezones),
        ])
        .row(nav_row(&Screen::Profile, Screen::Settings)))
}

fn danger(ctx: &Ctx<'_>) -> Result<Ui, Fail> {
    let user = ctx.user()?;
    let mut ui = Ui::new().heading(Screen::Danger.trail("⚠️ Опасное", None));
    if user.role == UserRole::Owner {
        ui = ui
            .text("Удаление стирает все списки, задачи и покупки. Отменить это нельзя.")
            .row(vec![button(
                "🗑 Удалить пространство",
                Action::HouseholdDeleteStart,
            )]);
    } else {
        ui = ui
            .text("После выхода вернуться можно только по новому приглашению.")
            .row(vec![back_button("🚪 Выйти", Screen::ConfirmLeave)]);
    }
    Ok(ui.row(nav_row(&Screen::Danger, Screen::Settings)))
}

fn notifications(ctx: &Ctx<'_>) -> Result<Ui, Fail> {
    let settings = NotificationSettings::from_settings(&ctx.user()?.settings);
    // Переключатель называет действие, а не текущее состояние.
    let toggle = |value: bool, setting: Setting| {
        button(
            if value { "Выкл" } else { "Вкл" },
            Action::Toggle { setting },
        )
    };

    let mut ui = Ui::new().heading(Screen::Notifications.trail("Уведомления", None));

    ui = ui.text(format!(
        "🔔 Напоминания: {}",
        if settings.reminders_enabled {
            format!("за {}", ru::minutes(i64::from(settings.lead_minutes)))
        } else {
            "выкл".to_owned()
        }
    ));
    if settings.reminders_enabled {
        ui = ui
            .row(vec![
                back_button(
                    &format!("⏱ За {}", ru::minutes(i64::from(settings.lead_minutes))),
                    Screen::LeadTime,
                ),
                toggle(settings.reminders_enabled, Setting::Reminders),
            ])
            .row(vec![button(
                format!("без времени — в {}", settings.all_day_time),
                Action::TimeStart {
                    field: TimeField::AllDay,
                },
            )]);
    } else {
        ui = ui.row(vec![toggle(settings.reminders_enabled, Setting::Reminders)]);
    }

    ui = ui.rule().text(format!(
        "🌅 Утренняя сводка: {}",
        if settings.digest_enabled {
            settings.digest_time.clone()
        } else {
            "выкл".to_owned()
        }
    ));
    ui = if settings.digest_enabled {
        ui.row(vec![
            button(
                format!("🕗 Время сводки: {}", settings.digest_time),
                Action::TimeStart {
                    field: TimeField::Digest,
                },
            ),
            toggle(settings.digest_enabled, Setting::Digest),
        ])
        .text(format!(
            "Задачи в сводке: {}",
            match settings.digest_scope {
                DigestScope::All => "все в семье",
                DigestScope::Mine => "только мои",
            }
        ))
        .row(vec![button(
            match settings.digest_scope {
                DigestScope::All => "👤 Только мои",
                DigestScope::Mine => "👥 Все в семье",
            },
            Action::Toggle {
                setting: Setting::DigestScope,
            },
        )])
    } else {
        ui.row(vec![toggle(settings.digest_enabled, Setting::Digest)])
    };

    ui = ui.rule().text(format!(
        "👤 О назначениях: {}",
        on_off(settings.assignment_enabled)
    ));
    ui = ui.row(vec![toggle(
        settings.assignment_enabled,
        Setting::Assignment,
    )]);

    ui = ui.rule().text(format!(
        "🌙 Тихие часы: {}",
        if settings.quiet_hours_enabled {
            format!("{}–{}", settings.quiet_start, settings.quiet_end)
        } else {
            "выкл".to_owned()
        }
    ));
    ui = if settings.quiet_hours_enabled {
        ui.row(vec![
            button(
                format!("Начало тихих: {}", settings.quiet_start),
                Action::TimeStart {
                    field: TimeField::QuietStart,
                },
            ),
            button(
                format!("Конец тихих: {}", settings.quiet_end),
                Action::TimeStart {
                    field: TimeField::QuietEnd,
                },
            ),
        ])
        .row(vec![toggle(
            settings.quiet_hours_enabled,
            Setting::QuietHours,
        )])
    } else {
        ui.row(vec![toggle(
            settings.quiet_hours_enabled,
            Setting::QuietHours,
        )])
    };

    Ok(ui.row(nav_row(&Screen::Notifications, Screen::Settings)))
}

fn lead_time(ctx: &Ctx<'_>) -> Result<Ui, Fail> {
    let settings = NotificationSettings::from_settings(&ctx.user()?.settings);
    let lead = |minutes: u16| {
        let mark = if settings.lead_minutes == minutes {
            "● "
        } else {
            ""
        };
        button(format!("{mark}{minutes} мин"), Action::SetLead { minutes })
    };
    Ok(Ui::new()
        .heading(Screen::LeadTime.trail("За сколько напоминать?", None))
        .text(format!(
            "Сейчас: за {}.",
            ru::minutes(i64::from(settings.lead_minutes))
        ))
        .row(vec![lead(5), lead(15), lead(30)])
        .row(vec![lead(60), button("Своё…", Action::LeadStart)])
        .row(nav_row(&Screen::LeadTime, Screen::Notifications)))
}

fn timezones() -> Ui {
    let mut ui = Ui::new().heading(Screen::Timezones.trail("Часовой пояс", None));
    for chunk in SUGGESTED_TIMEZONES.chunks(2) {
        ui = ui.row(
            chunk
                .iter()
                .map(|zone| {
                    button(
                        *zone,
                        Action::SetTimezone {
                            zone: (*zone).to_owned(),
                        },
                    )
                })
                .collect(),
        );
    }
    ui.row(vec![button(
        "Как в пространстве",
        Action::SetTimezone {
            zone: String::new(),
        },
    )])
    .row(nav_row(&Screen::Timezones, Screen::Profile))
}

async fn family(ctx: &mut Ctx<'_>) -> Result<Ui, Fail> {
    ctx.require_owner()?;
    let me = ctx.user()?.id;
    let household_id = ctx.household()?.id;
    let members = users::list_active(&mut *ctx.conn, household_id).await?;

    let mut ui = Ui::new().heading(Screen::Family.trail("Семья", None));
    let lines: Vec<String> = members
        .iter()
        .map(|member| {
            let icon = if member.role == UserRole::Owner {
                "👑"
            } else {
                "👤"
            };
            let you = if member.id == me { " (вы)" } else { "" };
            format!("{icon} {}{you}", member.display_name)
        })
        .collect();
    ui = ui.text(lines.join("\n"));
    ui = ui.row(vec![back_button("➕ Пригласить", Screen::Invites)]);
    for member in members.iter().filter(|member| member.id != me) {
        ui = ui.row(vec![back_button(
            &format!("👤 {}", clip(&member.display_name, 30)),
            Screen::Member { user_id: member.id },
        )]);
    }
    Ok(ui.row(nav_row(&Screen::Family, Screen::Settings)))
}

async fn integrations(ctx: &mut Ctx<'_>, page: u32) -> Result<Ui, Fail> {
    ctx.require_owner()?;
    let household_id = ctx.household()?.id;
    let active = tokens::list_active(&mut *ctx.conn, household_id, ctx.now).await?;
    let (start, end, page, pages) = page_bounds(active.len(), page);
    let here = |page: usize| Screen::Integrations {
        page: u32::try_from(page).unwrap_or(0),
    };
    let current = here(page);

    let mut ui = Ui::new().heading(current.trail(ru::INTEGRATIONS_TITLE, None));
    if active.is_empty() {
        ui = ui.text(ru::INTEGRATIONS_EMPTY);
    } else {
        for token in &active[start..end] {
            ui = ui
                .text(format!("🔑 {} · {}", token.name, token.prefix))
                .text(format!("Области: {}", token.scopes.join(", ")))
                .text(ru::token_last_used(token.last_used_at, ctx.tz, ctx.now))
                .row(vec![button(
                    ru::token_revoke_button(&clip(&token.name, 30), &token.prefix),
                    Action::Go {
                        to: Screen::ConfirmRevokeToken { token_id: token.id },
                    },
                )]);
        }
    }
    let ui = pager(ui, page, pages, here);
    let mut row = vec![button(ru::ISSUE_HA_TOKEN_BUTTON, Action::IssueHaToken)];
    row.extend(nav_row(&current, Screen::Settings));
    Ok(ui.row(row))
}

async fn confirm_revoke(ctx: &mut Ctx<'_>, token_id: Uuid) -> Result<Ui, Fail> {
    ctx.require_owner()?;
    let household_id = ctx.household()?.id;
    let token = tokens::find_by_id(&mut *ctx.conn, token_id)
        .await?
        .filter(|token| token.household_id == household_id)
        .ok_or(DomainError::NotFound)?;
    let screen = Screen::ConfirmRevokeToken { token_id };
    let question = ru::confirm_revoke_token(&clip(&token.name, 40), &token.prefix);
    Ok(screen_heading(&screen, &question, None)
        .text(ru::TOKEN_STOPS_WORKING)
        .row({
            let mut row = vec![button("Отозвать", Action::RevokeToken { token_id })];
            row.extend(nav_row(&screen, Screen::Integrations { page: 0 }));
            row
        }))
}

async fn member(ctx: &mut Ctx<'_>, user_id: Uuid) -> Result<Ui, Fail> {
    ctx.require_owner()?;
    let household_id = ctx.household()?.id;
    let member = users::get(&mut *ctx.conn, household_id, user_id).await?;
    Ok(Ui::new()
        .heading(Screen::Member { user_id }.trail(&member.display_name, None))
        .text(if member.role == UserRole::Owner {
            "Владелец"
        } else {
            "Участник"
        })
        .row(vec![
            button("👑 Передать владение", Action::TransferAsk { user_id }),
            button("🗑 Удалить", Action::MemberRemoveAsk { user_id }),
        ])
        .row(nav_row(&Screen::Member { user_id }, Screen::Family)))
}

async fn confirm_remove(ctx: &mut Ctx<'_>, user_id: Uuid) -> Result<Ui, Fail> {
    ctx.require_owner()?;
    let household_id = ctx.household()?.id;
    let member = users::get(&mut *ctx.conn, household_id, user_id).await?;
    let screen = Screen::ConfirmRemove { user_id };
    let question = format!("Удалить участника «{}»?", clip(&member.display_name, 40));
    Ok(screen_heading(&screen, &question, None)
        .text("Доступ прекратится сразу, назначенные задачи останутся без исполнителя.")
        .row({
            let mut row = vec![button("🗑 Да, удалить", Action::MemberRemove { user_id })];
            row.extend(nav_row(&screen, Screen::Member { user_id }));
            row
        }))
}

async fn confirm_transfer(ctx: &mut Ctx<'_>, user_id: Uuid) -> Result<Ui, Fail> {
    ctx.require_owner()?;
    let household_id = ctx.household()?.id;
    let member = users::get(&mut *ctx.conn, household_id, user_id).await?;
    let screen = Screen::ConfirmTransfer { user_id };
    let question = format!("Передать владение «{}»?", clip(&member.display_name, 40));
    Ok(screen_heading(&screen, &question, None)
        .text("Вы станете обычным участником и не сможете управлять семьёй.")
        .row({
            let mut row = vec![button("👑 Да, передать", Action::Transfer { user_id })];
            row.extend(nav_row(&screen, Screen::Member { user_id }));
            row
        }))
}

async fn invites_screen(ctx: &mut Ctx<'_>) -> Result<Ui, Fail> {
    ctx.require_owner()?;
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;
    let active = invites::list_active(&mut *ctx.conn, household_id, &actor, ctx.now).await?;

    let mut ui = Ui::new().heading(Screen::Invites.trail("Приглашения", None));
    if active.is_empty() {
        ui = ui.text("Активных приглашений нет.");
    } else {
        ui = ui.text(format!(
            "Активных: {} из {}. Коды в базе не хранятся, поэтому ссылку можно увидеть только при создании.",
            active.len(),
            invites::MAX_ACTIVE
        ));
        for invite in &active {
            let until = invite.expires_at.with_timezone(&ctx.tz);
            ui = ui.row(vec![button(
                format!("🚫 Отозвать · до {}", until.format("%d.%m %H:%M")),
                Action::InviteRevoke {
                    invite_id: invite.id,
                },
            )]);
        }
    }
    Ok(ui
        .row(vec![button("➕ Создать приглашение", Action::InviteCreate)])
        .row(nav_row(&Screen::Invites, Screen::Family)))
}

fn source_label(actor_type: ActorType) -> Option<&'static str> {
    match actor_type {
        ActorType::User => None,
        ActorType::System => Some("система"),
        ActorType::HomeAssistant => Some("Home Assistant"),
        ActorType::Voice => Some("голос"),
    }
}

fn payload_text(payload: &Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("—")
        .to_owned()
}

fn role_label(role: &str) -> &'static str {
    match role {
        "owner" => "владелец",
        "member" => "участник",
        _ => "—",
    }
}

/// Строка журнала. В неё попадают только имена и роли из payload.
pub fn journal_line(event: &AuditEvent, tz: chrono_tz::Tz) -> String {
    let when = event.created_at.with_timezone(&tz);
    let stamp = format!(
        "{} {} {}",
        when.format("%-d"),
        ru::month_short(chrono::Datelike::month(&when)),
        when.format("%H:%M")
    );
    let name = payload_text(&event.payload, "display_name");
    let actor = payload_text(&event.payload, "actor_name");
    let what = match event.event_type {
        AuditEventType::HouseholdCreated => "Пространство создано".to_owned(),
        AuditEventType::MemberJoined => format!("Присоединился(-ась): {name}"),
        AuditEventType::MemberLeft => format!("Вышел(-ла): {name}"),
        AuditEventType::MemberRemoved => format!("Удалён участник: {name} (удалил: {actor})"),
        AuditEventType::RoleChanged => format!(
            "Роль {name}: {} → {}",
            role_label(&payload_text(&event.payload, "from")),
            role_label(&payload_text(&event.payload, "to"))
        ),
        AuditEventType::InviteCreated => "Создано приглашение".to_owned(),
        AuditEventType::InviteUsed => format!("Приглашение использовано: {actor}"),
        AuditEventType::InviteRevoked => "Приглашение отозвано".to_owned(),
        AuditEventType::HouseholdDeleted => "Пространство удалено".to_owned(),
        AuditEventType::TokenCreated
        | AuditEventType::TokenRevoked
        | AuditEventType::AuthFailed
        | AuditEventType::RateLimited
        | AuditEventType::LlmValidationFailed
        | AuditEventType::AuthFailureThresholdExceeded
        | AuditEventType::AdminLogin
        | AuditEventType::AdminLoginFailed
        | AuditEventType::AdminSetupCodeFailed
        | AuditEventType::AdminAccountCreated
        | AuditEventType::AdminPasswordChanged
        | AuditEventType::AdminRecoveryIssued
        | AuditEventType::AdminSettingChanged
        | AuditEventType::AdminTelegramLinked
        | AuditEventType::AdminTelegramUnlinked
        | AuditEventType::OwnerClaimIssued
        | AuditEventType::AdminTelegramLinkIssued
        | AuditEventType::HouseholdExported => "Служебное событие".to_owned(),
    };
    match source_label(event.actor_type) {
        Some(source) => format!("{stamp} · {what} · источник: {source}"),
        None => format!("{stamp} · {what}"),
    }
}

async fn journal(ctx: &mut Ctx<'_>, page: u32) -> Result<Ui, Fail> {
    ctx.require_owner()?;
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;
    let events = audit::membership_journal(
        &mut *ctx.conn,
        household_id,
        &actor,
        ctx.now,
        None,
        audit::MAX_PAGE,
    )
    .await?;

    let mut ui = Ui::new().heading(Screen::Journal { page }.trail("Журнал за 90 дней", None));
    if events.is_empty() {
        return Ok(ui
            .text("Событий пока нет.")
            .row(nav_row(&Screen::Journal { page }, Screen::Settings)));
    }

    let pages = events.len().div_ceil(PAGE_SIZE).max(1);
    let page = usize::try_from(page).unwrap_or(0).min(pages - 1);
    let current = Screen::Journal {
        page: u32::try_from(page).unwrap_or(0),
    };
    let slice = &events[page * PAGE_SIZE..((page + 1) * PAGE_SIZE).min(events.len())];
    let lines: Vec<String> = slice
        .iter()
        .map(|event| journal_line(event, ctx.tz))
        .collect();
    ui = ui.text(lines.join("\n"));
    if i64::try_from(events.len()).is_ok_and(|count| count >= audit::MAX_PAGE) {
        ui = ui.text(format!("Показаны последние {} событий.", audit::MAX_PAGE));
    }
    if pages > 1 {
        let mut row = Vec::new();
        if page > 0 {
            row.push(back_button(
                "←",
                Screen::Journal {
                    page: u32::try_from(page - 1).unwrap_or(0),
                },
            ));
        }
        if page + 1 < pages {
            row.push(back_button(
                "→",
                Screen::Journal {
                    page: u32::try_from(page + 1).unwrap_or(0),
                },
            ));
        }
        ui = ui
            .text(format!("Страница {} из {pages}", page + 1))
            .row(row);
    }
    Ok(ui.row(nav_row(&current, Screen::Settings)))
}

// ---------------------------------------------------------------------
// Действия
// ---------------------------------------------------------------------

/// Выбрать личный часовой пояс; пустая строка возвращает пояс household.
pub async fn set_timezone(ctx: &mut Ctx<'_>, zone: &str) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;
    let timezone = if zone.is_empty() {
        None
    } else {
        Some(validate_timezone(zone)?)
    };
    let user = users::update_profile(
        &mut *ctx.conn,
        household_id,
        &actor,
        ProfileUpdate {
            timezone: Some(timezone),
            ..ProfileUpdate::default()
        },
        ctx.now,
    )
    .await?;
    ctx.tz = display_timezone(Some(&user), ctx.household.as_ref());
    ctx.toast("Часовой пояс обновлён");
    finish_settings_change(ctx, user, Screen::Profile, Some(ReleaseTrigger::Timezone)).await
}

async fn update_notifications(
    ctx: &mut Ctx<'_>,
    update: NotificationSettingsUpdate,
    trigger: Option<ReleaseTrigger>,
) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;
    let user = users::update_profile(
        &mut *ctx.conn,
        household_id,
        &actor,
        ProfileUpdate {
            notifications: Some(update),
            ..ProfileUpdate::default()
        },
        ctx.now,
    )
    .await?;
    finish_settings_change(ctx, user, Screen::Notifications, trigger).await
}

/// Переключить настройку уведомлений.
pub async fn toggle(ctx: &mut Ctx<'_>, setting: Setting) -> Result<(), Fail> {
    let current = NotificationSettings::from_settings(&ctx.user()?.settings);
    let update = match setting {
        Setting::Reminders => NotificationSettingsUpdate {
            reminders_enabled: Some(!current.reminders_enabled),
            ..Default::default()
        },
        Setting::Digest => NotificationSettingsUpdate {
            digest_enabled: Some(!current.digest_enabled),
            ..Default::default()
        },
        Setting::DigestScope => NotificationSettingsUpdate {
            digest_scope: Some(match current.digest_scope {
                DigestScope::All => DigestScope::Mine,
                DigestScope::Mine => DigestScope::All,
            }),
            ..Default::default()
        },
        Setting::Assignment => NotificationSettingsUpdate {
            assignment_enabled: Some(!current.assignment_enabled),
            ..Default::default()
        },
        Setting::QuietHours => NotificationSettingsUpdate {
            quiet_hours_enabled: Some(!current.quiet_hours_enabled),
            ..Default::default()
        },
    };
    // Выключение тихих часов — ручной выпуск. Включение ничего не ускоряет.
    let trigger = (setting == Setting::QuietHours && current.quiet_hours_enabled)
        .then_some(ReleaseTrigger::Disabled);
    update_notifications(ctx, update, trigger).await
}

/// Выбрать время напоминания.
pub async fn set_lead(ctx: &mut Ctx<'_>, minutes: u16) -> Result<(), Fail> {
    update_notifications(
        ctx,
        NotificationSettingsUpdate {
            lead_minutes: Some(minutes),
            ..Default::default()
        },
        None,
    )
    .await
}

/// Создать приглашение и показать ссылку.
pub async fn invite_create(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    ctx.require_owner()?;
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;
    let created = match invites::create(&mut *ctx.conn, household_id, &actor, ctx.now).await {
        Ok(created) => created,
        Err(DomainError::Conflict { details, .. }) => {
            if details.get("reason").and_then(Value::as_str) == Some(invites::RATE_LIMIT_REASON) {
                let seconds = details
                    .get("retry_after")
                    .and_then(Value::as_u64)
                    .unwrap_or(3_600);
                if let Some(audit) = ctx.audit {
                    audit
                        .rate_limited(
                            crate::security_audit::RateLimitEvent {
                                limit: crate::security_audit::INVITES_LIMIT,
                                key: crate::security_audit::LimitKey::Household(household_id),
                                retry_after: seconds,
                                household_id: Some(household_id),
                                actor: actor.clone(),
                            },
                            ctx.now,
                        )
                        .await;
                }
                let minutes = i64::try_from(seconds.div_ceil(60).max(1)).unwrap_or(60);
                return Err(Fail::User(format!(
                    "Не больше {} приглашений в час. Попробуйте через {}.",
                    invites::MAX_PER_HOUR,
                    ru::minutes(minutes)
                )));
            }
            return Err(Fail::User(format!(
                "Уже есть {} активных приглашений. Отзовите ненужные и попробуйте снова.",
                invites::MAX_ACTIVE
            )));
        }
        Err(error) => return Err(error.into()),
    };
    ctx.present(Screen::InviteCreated {
        invite_id: created.invite.id,
        code: created.code,
    })
    .await
}

/// Отозвать приглашение.
pub async fn invite_revoke(ctx: &mut Ctx<'_>, invite_id: Uuid) -> Result<(), Fail> {
    ctx.require_owner()?;
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;
    invites::revoke(&mut *ctx.conn, household_id, &actor, invite_id, ctx.now).await?;
    ctx.toast("Приглашение отозвано");
    ctx.present(Screen::Invites).await
}

/// Отозвать API-токен. Владелец и принадлежность токена проверяются по базе
/// под блокировкой household до отзыва: устаревшая кнопка и чужой household
/// получают отказ.
pub async fn revoke_token(ctx: &mut Ctx<'_>, token_id: Uuid) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;
    let owner = users::lock_and_require_owner(&mut *ctx.conn, household_id, &actor).await?;
    let actor = Actor::user(owner.id, owner.role);

    let token = tokens::find_by_id(&mut *ctx.conn, token_id)
        .await?
        .filter(|token| token.household_id == household_id)
        .ok_or(DomainError::NotFound)?;

    let (_, revoked_now) =
        crate::auth::tokens::revoke(&mut *ctx.conn, token.id, &actor, ctx.now).await?;
    ctx.banner(if revoked_now {
        ru::TOKEN_REVOKED
    } else {
        ru::TOKEN_ALREADY_REVOKED
    });
    ctx.present(Screen::Integrations { page: 0 }).await
}

/// Выпустить токен для Home Assistant и показать его один раз.
pub async fn issue_ha_token(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;
    let owner = users::lock_and_require_owner(&mut *ctx.conn, household_id, &actor).await?;
    let actor = Actor::user(owner.id, owner.role);

    let scopes: Vec<String> = ["ha:read", "ha:write", "capture:write"]
        .map(str::to_owned)
        .to_vec();
    let issued = crate::auth::tokens::issue(
        &mut *ctx.conn,
        household_id,
        ru::HA_TOKEN_NAME,
        &scopes,
        None,
        &actor,
        ctx.now,
    )
    .await?;

    // Сначала экран: кнопка нажата на якоре, правка на месте уже показывает
    // новый префикс. Сообщение с секретом идёт следом и засыпает якорь (D6).
    ctx.present(Screen::Integrations { page: 0 }).await?;
    enqueue_secret_message(ctx, household_id, &issued.token).await
}

/// Поставить отдельное сообщение с открытым токеном под спойлером.
async fn enqueue_secret_message(
    ctx: &mut Ctx<'_>,
    household_id: Uuid,
    token: &str,
) -> Result<(), Fail> {
    let ui = Ui::new().row(vec![button(ru::SECRET_SAVED_BUTTON, Action::DismissSecret)]);
    let buttons = issue_and_render(
        &mut *ctx.conn,
        ctx.sender.id,
        Some(household_id),
        &ui,
        Scope::Notice,
        ctx.now,
    )
    .await?;
    let html = format!(
        "<p><tg-spoiler>{}</tg-spoiler></p>\n<p>{}</p>\n{buttons}",
        escape(token),
        escape(ru::SECRET_MESSAGE_EXPIRES),
    );
    outbox::enqueue(
        &mut *ctx.conn,
        ctx.chat_id,
        &Outgoing::Message {
            html,
            rich: true,
            delete_after: Some(SECRET_MESSAGE_TTL),
            disable_preview: false,
            replaces: Vec::new(),
        },
        None,
        ctx.now,
    )
    .await?;
    Ok(())
}

/// Удалить сообщение с одноразовым секретом через outbox.
///
/// Роль владельца не проверяется: убрать сообщение может любой его получатель,
/// в том числе бывший владелец. Экран не перерисовывается — сообщение с
/// секретом не является экраном навигации.
pub async fn dismiss_secret(ctx: &mut Ctx<'_>, message_id: i64) -> Result<(), Fail> {
    outbox::enqueue(
        &mut *ctx.conn,
        ctx.chat_id,
        &Outgoing::Delete {
            message_id,
            cleanup: false,
        },
        Some(&delete_dedupe_key(ctx.chat_id, message_id)),
        ctx.now,
    )
    .await?;
    ctx.toast(ru::SECRET_MESSAGE_DELETED);
    Ok(())
}

/// Запросить подтверждение удаления участника.
pub async fn member_remove_ask(ctx: &mut Ctx<'_>, user_id: Uuid) -> Result<(), Fail> {
    ctx.present(Screen::ConfirmRemove { user_id }).await
}

/// Удалить участника.
pub async fn member_remove(ctx: &mut Ctx<'_>, user_id: Uuid) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;
    let change = match members::remove(&mut *ctx.conn, household_id, &actor, user_id, ctx.now).await
    {
        Ok(change) => change,
        Err(DomainError::Conflict { .. }) => {
            return Err(Fail::User("Владельца удалить нельзя.".into()));
        }
        Err(error) => return Err(error.into()),
    };
    ctx.deliver_notices(&change).await?;
    ctx.toast("Участник удалён");
    ctx.present(Screen::Family).await
}

/// Запросить подтверждение передачи владения.
pub async fn transfer_ask(ctx: &mut Ctx<'_>, user_id: Uuid) -> Result<(), Fail> {
    ctx.present(Screen::ConfirmTransfer { user_id }).await
}

/// Передать владение.
pub async fn transfer(ctx: &mut Ctx<'_>, user_id: Uuid) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;
    let change =
        members::transfer_ownership(&mut *ctx.conn, household_id, &actor, user_id, ctx.now).await?;
    ctx.deliver_notices(&change).await?;
    let me = ctx.user()?.id;
    ctx.user = Some(users::get(&mut *ctx.conn, household_id, me).await?);
    ctx.toast("Владение передано");
    ctx.present(Screen::Settings).await
}

/// Запросить подтверждение выхода.
pub async fn leave_ask(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    ctx.present(Screen::ConfirmLeave).await
}

/// Выйти из household.
pub async fn leave(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    let household_id = ctx.household()?.id;
    let actor = ctx.actor()?;
    let change = match members::leave(&mut *ctx.conn, household_id, &actor, ctx.now).await {
        Ok(change) => change,
        Err(DomainError::Conflict { .. }) => {
            return Err(Fail::User(
                "Владелец не может выйти: сначала передайте владение другому участнику.".into(),
            ));
        }
        Err(error) => return Err(error.into()),
    };
    ctx.deliver_notices(&change).await?;
    ctx.user = None;
    ctx.household = None;
    crate::telegram::views::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
    ctx.say("Вы вышли из пространства. Чтобы присоединиться снова, понадобится новое приглашение.")
        .await
}
