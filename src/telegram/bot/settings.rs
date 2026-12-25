//! Настройки, участники, приглашения и журнал.

use serde_json::Value;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::identity::{AuditEvent, AuditEventType};
use crate::domain::models::{Actor, ActorType, Household, User, UserRole};
use crate::domain::settings::{
    ALLOWED_OVERDUE_REPEAT_HOURS, DigestScope, MAX_OVERDUE_REPEAT, MAX_REMINDER_OFFSETS,
    NotificationSettings, NotificationSettingsUpdate, ProfileUpdate, ReminderMinPriority,
    SUGGESTED_TIMEZONES, validate_timezone,
};
use crate::jobs::delivery;
use crate::jobs::release::{self, ReconcileKind, SettingsSnapshot};
use crate::storage::repositories::{audit, invites, items, members, saved_views, tokens, users};
use crate::telegram::callbacks::Scope;
use crate::telegram::outbox::{self, Outgoing};
use crate::telegram::rich::{Span, button, escape};
use crate::telegram::ru;

use super::model::{
    Action, PAGE_SIZE, ReminderOffsetTarget, Screen, Setting, TimeField, Ui, screen_heading,
};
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

/// Пресеты смещений напоминаний (до 7 дней), минуты.
const OFFSET_PRESETS: [u16; 8] = [5, 15, 30, 60, 180, 1440, 4320, 10_080];

/// Какая правка тихих часов запускает ручной выпуск отложенных.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReleaseTrigger {
    /// Тихие часы выключены.
    Disabled,
    /// Изменено начало или конец интервала.
    Boundaries,
    /// Изменён часовой пояс.
    Timezone,
    /// Включён обход тихих часов для срочных задач.
    UrgentBypass,
}

/// Баннер над экраном настроек после ручного выпуска.
pub(super) fn release_banner(
    trigger: ReleaseTrigger,
    settings: &NotificationSettings,
    count: usize,
) -> String {
    let count = i64::try_from(count).unwrap_or(i64::MAX);
    let noun = ru::plural(count, "уведомление", "уведомления", "уведомлений");
    if trigger == ReleaseTrigger::UrgentBypass {
        return format!("Срочные обходят тихие часы — накопилось {count} {noun} — ниже");
    }
    let reason = match (settings.quiet_hours_enabled, trigger) {
        (false, _) => "Тихие часы выключены.".to_owned(),
        (true, ReleaseTrigger::Timezone) => "Часовой пояс обновлён.".to_owned(),
        (true, _) => format!(
            "Тихие часы: {}–{}.",
            settings.quiet_start, settings.quiet_end
        ),
    };
    format!("{reason} Накопилось {count} {noun} — ниже")
}

/// Решение замыкания в [`apply_profile_update_with`] после чтения свежей строки
/// пользователя под `delivery::recipient_lock`.
pub(super) enum ProfileUpdatePlan {
    /// Применить правку профиля через `users::update_profile`.
    Apply(Box<ProfileUpdate>),
    /// Ничего не менять в БД, но показать экран (опционально с toast/banner).
    Noop {
        toast: Option<&'static str>,
        banner: Option<&'static str>,
    },
}

/// Применить правку профиля/настроек с соблюдением строгого порядка
/// блокировок `delivery::recipient_lock` → `users FOR UPDATE` и двухфазного
/// `jobs::release` вокруг `ctx.present(screen)`.
///
/// При `DomainError::Validation` возвращает `Ok(Err(error))` без отрисовки
/// экрана, чтобы форма могла показать inline-ошибку.
pub(super) async fn apply_profile_update(
    ctx: &mut Ctx<'_>,
    update: ProfileUpdate,
    screen: Screen,
    trigger: Option<ReleaseTrigger>,
    toast: Option<&str>,
    clear_form: bool,
) -> Result<Result<(), DomainError>, Fail> {
    apply_profile_update_with(
        ctx,
        |_| ProfileUpdatePlan::Apply(Box::new(update)),
        screen,
        trigger,
        toast,
        clear_form,
    )
    .await
}

/// Вариант [`apply_profile_update`] для read-modify-write: читает актуальную
/// строку пользователя (`users::get`) **после** захвата `delivery::recipient_lock`
/// и передаёт её в `build` для формирования правки (или no-op).
pub(super) async fn apply_profile_update_with<F>(
    ctx: &mut Ctx<'_>,
    build: F,
    screen: Screen,
    trigger: Option<ReleaseTrigger>,
    toast: Option<&str>,
    clear_form: bool,
) -> Result<Result<(), DomainError>, Fail>
where
    F: FnOnce(&User) -> ProfileUpdatePlan,
{
    let household = ctx.household()?.clone();
    let actor = ctx.actor()?;
    let user_id = ctx.user()?.id;

    delivery::recipient_lock(&mut *ctx.conn, user_id).await?;

    let fresh = users::get(&mut *ctx.conn, household.id, user_id).await?;
    let before = SettingsSnapshot::from_user(
        &fresh.settings,
        fresh.timezone.as_deref(),
        Some(&household.timezone),
    );

    let update = match build(&fresh) {
        ProfileUpdatePlan::Apply(update) => *update,
        ProfileUpdatePlan::Noop {
            toast: noop_toast,
            banner,
        } => {
            ctx.tz = display_timezone(Some(&fresh), ctx.household.as_ref());
            ctx.user = Some(fresh);
            if clear_form {
                crate::telegram::views::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
            }
            if let Some(text) = noop_toast {
                ctx.toast(text);
            }
            if let Some(text) = banner {
                ctx.banner(text);
            }
            Box::pin(ctx.present(screen)).await?;
            return Ok(Ok(()));
        }
    };

    let updated =
        match users::update_profile(&mut *ctx.conn, household.id, &actor, update, ctx.now).await {
            Ok(user) => user,
            Err(error @ DomainError::Validation(_)) => return Ok(Err(error)),
            Err(error) => return Err(error.into()),
        };

    let after = SettingsSnapshot::from_user(
        &updated.settings,
        updated.timezone.as_deref(),
        Some(&household.timezone),
    );
    ctx.tz = display_timezone(Some(&updated), ctx.household.as_ref());
    ctx.user = Some(updated);

    if clear_form {
        crate::telegram::views::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
    }
    if let Some(toast) = toast {
        ctx.toast(toast);
    }

    let prepared =
        release::prepare_settings_reconcile(&mut *ctx.conn, user_id, &before, &after, ctx.now)
            .await?;
    if prepared.released_count() > 0 {
        let effective_trigger = match prepared.kind() {
            ReconcileKind::UrgentBypass => Some(ReleaseTrigger::UrgentBypass),
            ReconcileKind::Manual => trigger,
            ReconcileKind::None => None,
        };
        if let Some(trigger) = effective_trigger {
            ctx.banner(release_banner(
                trigger,
                &after.settings,
                prepared.released_count(),
            ));
        }
    }
    drop(before);
    drop(after);
    Box::pin(ctx.present(screen)).await?;
    release::commit_settings_reconcile(&mut *ctx.conn, prepared, ctx.now).await?;
    Ok(Ok(()))
}

/// Собрать экран раздела «Настройки».
pub async fn view(ctx: &mut Ctx<'_>, screen: &Screen) -> Result<Ui, Fail> {
    match screen {
        Screen::Settings => settings(ctx),
        Screen::Profile => profile(ctx),
        Screen::Danger => danger(ctx),
        Screen::Notifications => notifications(ctx).await,
        Screen::ReminderSettings => reminder_settings(ctx),
        Screen::ReminderOffsets { target } => reminder_offsets(ctx, *target),
        Screen::OverdueSettings => overdue_settings(ctx),
        Screen::DigestSettings => digest_settings(ctx).await,
        Screen::DigestViewPicker { page } => digest_view_picker(ctx, *page).await,
        Screen::QuietSettings => quiet_settings(ctx),
        Screen::LeadTime => reminder_offsets(ctx, ReminderOffsetTarget::Tasks),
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

fn format_offsets(offsets: &[u16]) -> String {
    offsets
        .iter()
        .map(|&minutes| ru::lead_time_label(minutes))
        .collect::<Vec<_>>()
        .join(", ")
}

fn min_priority_label(priority: ReminderMinPriority) -> &'static str {
    match priority {
        ReminderMinPriority::All => "Все",
        ReminderMinPriority::Normal => "Обычные+",
        ReminderMinPriority::High => "Высокие+",
        ReminderMinPriority::Urgent => "Срочные",
    }
}

async fn resolve_digest_view_name(
    ctx: &mut Ctx<'_>,
    view_id: Option<Uuid>,
) -> Result<Option<String>, Fail> {
    let Some(view_id) = view_id else {
        return Ok(None);
    };
    let household_id = ctx.household()?.id;
    let user_id = ctx.user()?.id;
    match saved_views::get_visible(&mut *ctx.conn, household_id, view_id, Some(user_id)).await {
        Ok(view) => Ok(Some(view.name)),
        Err(DomainError::NotFound) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn notifications(ctx: &mut Ctx<'_>) -> Result<Ui, Fail> {
    let settings = NotificationSettings::from_settings(&ctx.user()?.settings);
    let view_name = resolve_digest_view_name(ctx, settings.digest_view_id).await?;
    // Переключатель называет действие, а не текущее состояние.
    let toggle = |value: bool, setting: Setting| {
        button(
            if value { "Выкл" } else { "Вкл" },
            Action::Toggle {
                setting,
                back: Some(Box::new(Screen::Notifications)),
            },
        )
    };

    let mut ui = Ui::new().heading(Screen::Notifications.trail("Уведомления", None));

    // 1. Напоминания о сроках
    let reminder_summary = if settings.reminders_enabled {
        let mut parts = vec![format!(
            "за {}",
            format_offsets(&settings.effective_task_offsets())
        )];
        if settings.reminder_min_priority != ReminderMinPriority::All {
            parts.push(min_priority_label(settings.reminder_min_priority).to_owned());
        }
        parts.join(" · ")
    } else {
        "выкл".to_owned()
    };
    ui = ui.text(format!("🔔 Напоминания о сроках: {reminder_summary}"));
    if settings.reminders_enabled {
        ui = ui.row(vec![
            back_button("⚙️ Настроить напоминания", Screen::ReminderSettings),
            toggle(settings.reminders_enabled, Setting::Reminders),
        ]);
    } else {
        ui = ui.row(vec![toggle(settings.reminders_enabled, Setting::Reminders)]);
    }

    // 2. Сводки (подэкран доступен всегда, чтобы можно было включить вечернюю сводку
    // даже при выключенной утренней).
    let digest_summary = {
        let mut parts = Vec::new();
        if settings.digest_enabled {
            parts.push(format!("утро {}", settings.digest_time));
        }
        if settings.evening_digest_enabled {
            parts.push(format!("вечер {}", settings.evening_digest_time));
        }
        if let Some(name) = view_name.as_deref()
            && settings.digest_enabled
        {
            parts.push(format!("вид «{}»", clip(name, 20)));
        }
        if parts.is_empty() {
            "выкл".to_owned()
        } else {
            parts.join(", ")
        }
    };
    ui = ui
        .rule()
        .text(format!("🌅 Сводки: {digest_summary}"))
        .row(vec![
            back_button("⚙️ Настроить сводки", Screen::DigestSettings),
            toggle(settings.digest_enabled, Setting::Digest),
        ]);

    // 3. О назначениях
    ui = ui
        .rule()
        .text(format!(
            "👤 О назначениях: {}",
            on_off(settings.assignment_enabled)
        ))
        .row(vec![toggle(
            settings.assignment_enabled,
            Setting::Assignment,
        )]);

    // 4. Тихие часы (кнопка настройки только при включённых тихих часах).
    let quiet_summary = if settings.quiet_hours_enabled {
        if settings.urgent_bypass_quiet_hours {
            format!(
                "{}–{} · срочные обходят",
                settings.quiet_start, settings.quiet_end
            )
        } else {
            format!("{}–{}", settings.quiet_start, settings.quiet_end)
        }
    } else {
        "выкл".to_owned()
    };
    ui = ui.rule().text(format!("🌙 Тихие часы: {quiet_summary}"));
    if settings.quiet_hours_enabled {
        ui = ui.row(vec![
            back_button("⚙️ Настроить тихие часы", Screen::QuietSettings),
            toggle(settings.quiet_hours_enabled, Setting::QuietHours),
        ]);
    } else {
        ui = ui.row(vec![toggle(
            settings.quiet_hours_enabled,
            Setting::QuietHours,
        )]);
    }

    Ok(ui.row(nav_row(&Screen::Notifications, Screen::Settings)))
}

fn reminder_settings(ctx: &Ctx<'_>) -> Result<Ui, Fail> {
    let settings = NotificationSettings::from_settings(&ctx.user()?.settings);
    let task_offsets = format_offsets(&settings.effective_task_offsets());
    let event_offsets = if settings.event_reminder_offsets.is_empty() {
        "как у задач".to_owned()
    } else {
        format_offsets(&settings.event_reminder_offsets)
    };
    let priority_btn = |priority: ReminderMinPriority| {
        let mark = if settings.reminder_min_priority == priority {
            "● "
        } else {
            ""
        };
        button(
            format!("{mark}{}", min_priority_label(priority)),
            Action::SetReminderMinPriority { priority },
        )
    };

    let mut ui = Ui::new()
        .heading(Screen::ReminderSettings.trail("Напоминания", None))
        .text(format!("⏱ Смещения задач: {task_offsets}"))
        .text(format!("🗓 Смещения событий: {event_offsets}"))
        .text(format!(
            "Порог приоритета: {}",
            min_priority_label(settings.reminder_min_priority)
        ))
        .text(format!("Задачи без времени: в {}", settings.all_day_time))
        .text(format!(
            "Накануне: {}",
            if settings.all_day_eve_enabled {
                settings.all_day_eve_time.clone()
            } else {
                "выкл".to_owned()
            }
        ))
        .text(format!(
            "Повторы просроченных: {}",
            if settings.overdue_repeat_enabled {
                format!(
                    "каждые {} ч, до {}",
                    settings.overdue_repeat_hours, settings.overdue_repeat_max
                )
            } else {
                "выкл".to_owned()
            }
        ))
        .row(vec![
            priority_btn(ReminderMinPriority::All),
            priority_btn(ReminderMinPriority::Normal),
        ])
        .row(vec![
            priority_btn(ReminderMinPriority::High),
            priority_btn(ReminderMinPriority::Urgent),
        ])
        .row(vec![button(
            format!("без времени — в {}", settings.all_day_time),
            Action::TimeStart {
                field: TimeField::AllDay,
            },
        )]);

    if settings.all_day_eve_enabled {
        ui = ui.row(vec![
            button(
                format!("Накануне: {}", settings.all_day_eve_time),
                Action::TimeStart {
                    field: TimeField::AllDayEve,
                },
            ),
            button(
                "Накануне: Выкл",
                Action::Toggle {
                    setting: Setting::AllDayEve,
                    back: Some(Box::new(Screen::ReminderSettings)),
                },
            ),
        ]);
    } else {
        ui = ui.row(vec![button(
            "Накануне: Вкл",
            Action::Toggle {
                setting: Setting::AllDayEve,
                back: Some(Box::new(Screen::ReminderSettings)),
            },
        )]);
    }

    ui = ui
        .row(vec![
            back_button(
                "⏱ Смещения задач",
                Screen::ReminderOffsets {
                    target: ReminderOffsetTarget::Tasks,
                },
            ),
            back_button(
                "🗓 Смещения событий",
                Screen::ReminderOffsets {
                    target: ReminderOffsetTarget::Events,
                },
            ),
        ])
        .row(vec![back_button(
            "🔁 Повторы просроченных",
            Screen::OverdueSettings,
        )]);

    Ok(ui.row(nav_row(&Screen::ReminderSettings, Screen::Notifications)))
}

fn reminder_offsets(ctx: &Ctx<'_>, target: ReminderOffsetTarget) -> Result<Ui, Fail> {
    let settings = NotificationSettings::from_settings(&ctx.user()?.settings);
    let screen = Screen::ReminderOffsets { target };
    let (title, selected, status_line) = match target {
        ReminderOffsetTarget::Tasks => {
            let list = settings.effective_task_offsets();
            let line = format!(
                "Выбрано (до {MAX_REMINDER_OFFSETS}): {}",
                format_offsets(&list)
            );
            ("Смещения задач", list, line)
        }
        ReminderOffsetTarget::Events => {
            if settings.event_reminder_offsets.is_empty() {
                let inherited = format_offsets(&settings.effective_task_offsets());
                (
                    "Смещения событий",
                    Vec::new(),
                    format!("Сейчас: как у задач ({inherited})."),
                )
            } else {
                let list = settings.event_reminder_offsets.clone();
                let line = format!(
                    "Выбрано (до {MAX_REMINDER_OFFSETS}): {}",
                    format_offsets(&list)
                );
                ("Смещения событий", list, line)
            }
        }
    };

    let mut ui = Ui::new()
        .heading(screen.trail(title, None))
        .text(status_line);

    for chunk in OFFSET_PRESETS.chunks(3) {
        ui = ui.row(
            chunk
                .iter()
                .map(|&minutes| {
                    let mark = if selected.contains(&minutes) {
                        "✓ "
                    } else {
                        ""
                    };
                    button(
                        format!("{mark}{}", ru::lead_time_label(minutes)),
                        Action::ToggleReminderOffset { target, minutes },
                    )
                })
                .collect(),
        );
    }

    let custom: Vec<u16> = selected
        .iter()
        .copied()
        .filter(|m| !OFFSET_PRESETS.contains(m))
        .collect();
    if !custom.is_empty() {
        ui = ui.row(
            custom
                .into_iter()
                .map(|minutes| {
                    button(
                        format!("✓ {}", ru::lead_time_label(minutes)),
                        Action::ToggleReminderOffset { target, minutes },
                    )
                })
                .collect(),
        );
    }

    let mut extra_row = Vec::new();
    if target == ReminderOffsetTarget::Events {
        let mark = if settings.event_reminder_offsets.is_empty() {
            "● "
        } else {
            ""
        };
        extra_row.push(button(
            format!("{mark}Как у задач"),
            Action::ResetEventOffsets,
        ));
    }
    extra_row.push(button("Своё…", Action::LeadStart { target }));
    ui = ui.row(extra_row);

    Ok(ui.row(nav_row(&screen, Screen::ReminderSettings)))
}

fn overdue_settings(ctx: &Ctx<'_>) -> Result<Ui, Fail> {
    let settings = NotificationSettings::from_settings(&ctx.user()?.settings);
    let priority_btn = |priority: ReminderMinPriority| {
        let mark = if settings.overdue_min_priority == priority {
            "● "
        } else {
            ""
        };
        button(
            format!("{mark}{}", min_priority_label(priority)),
            Action::SetOverdueMinPriority { priority },
        )
    };

    let ui = Ui::new()
        .heading(Screen::OverdueSettings.trail("Просроченные", None))
        .text(format!(
            "🔁 Повторы просроченных: {}",
            on_off(settings.overdue_repeat_enabled)
        ))
        .text(format!(
            "Интервал: каждые {} ч · Макс. повторов: {} · Приоритет: {}",
            settings.overdue_repeat_hours,
            settings.overdue_repeat_max,
            min_priority_label(settings.overdue_min_priority)
        ))
        .row(vec![button(
            if settings.overdue_repeat_enabled {
                "Выкл"
            } else {
                "Вкл"
            },
            Action::Toggle {
                setting: Setting::OverdueRepeat,
                back: Some(Box::new(Screen::OverdueSettings)),
            },
        )])
        .row(
            ALLOWED_OVERDUE_REPEAT_HOURS
                .iter()
                .map(|&hours| {
                    let mark = if settings.overdue_repeat_hours == hours {
                        "● "
                    } else {
                        ""
                    };
                    button(
                        format!("{mark}{hours} ч"),
                        Action::SetOverdueRepeatHours { hours },
                    )
                })
                .collect(),
        )
        .row(
            (1..=MAX_OVERDUE_REPEAT)
                .map(|max| {
                    let mark = if settings.overdue_repeat_max == max {
                        "● "
                    } else {
                        ""
                    };
                    let label = ru::plural(i64::from(max), "повтор", "повтора", "повторов");
                    button(
                        format!("{mark}{max} {label}"),
                        Action::SetOverdueRepeatMax { max },
                    )
                })
                .collect(),
        )
        .row(vec![
            priority_btn(ReminderMinPriority::All),
            priority_btn(ReminderMinPriority::Normal),
        ])
        .row(vec![
            priority_btn(ReminderMinPriority::High),
            priority_btn(ReminderMinPriority::Urgent),
        ]);

    Ok(ui.row(nav_row(&Screen::OverdueSettings, Screen::ReminderSettings)))
}

async fn digest_settings(ctx: &mut Ctx<'_>) -> Result<Ui, Fail> {
    let settings = NotificationSettings::from_settings(&ctx.user()?.settings);
    let view_name = resolve_digest_view_name(ctx, settings.digest_view_id).await?;

    let mut ui = Ui::new()
        .heading(Screen::DigestSettings.trail("Сводки", None))
        .text(format!(
            "🌅 Утренняя сводка: {}",
            if settings.digest_enabled {
                settings.digest_time.clone()
            } else {
                "выкл".to_owned()
            }
        ));

    if settings.digest_enabled {
        ui = ui
            .row(vec![
                button(
                    format!("🕗 Время сводки: {}", settings.digest_time),
                    Action::TimeStart {
                        field: TimeField::Digest,
                    },
                ),
                button(
                    "Выкл",
                    Action::Toggle {
                        setting: Setting::Digest,
                        back: Some(Box::new(Screen::DigestSettings)),
                    },
                ),
            ])
            .text(format!(
                "Вид сводки: {}",
                view_name.as_deref().unwrap_or("Стандартная сводка")
            ))
            .row(vec![back_button(
                "📌 Вид сводки",
                Screen::DigestViewPicker { page: 0 },
            )]);
    } else {
        ui = ui.row(vec![button(
            "Вкл",
            Action::Toggle {
                setting: Setting::Digest,
                back: Some(Box::new(Screen::DigestSettings)),
            },
        )]);
    }

    if settings.digest_enabled || settings.evening_digest_enabled {
        ui = ui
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
                    back: Some(Box::new(Screen::DigestSettings)),
                },
            )])
            .text(format!(
                "Пропускать пустую: {}",
                on_off(settings.digest_skip_empty)
            ))
            .row(vec![button(
                if settings.digest_skip_empty {
                    "Пропускать пустую: Выкл"
                } else {
                    "Пропускать пустую: Вкл"
                },
                Action::Toggle {
                    setting: Setting::DigestSkipEmpty,
                    back: Some(Box::new(Screen::DigestSettings)),
                },
            )]);
    }

    ui = ui.rule().text(format!(
        "🌙 Вечерняя сводка: {}",
        if settings.evening_digest_enabled {
            settings.evening_digest_time.clone()
        } else {
            "выкл".to_owned()
        }
    ));
    if settings.evening_digest_enabled {
        ui = ui.row(vec![
            button(
                format!("🕗 Время вечерней: {}", settings.evening_digest_time),
                Action::TimeStart {
                    field: TimeField::EveningDigest,
                },
            ),
            button(
                "Вечерняя: Выкл",
                Action::Toggle {
                    setting: Setting::EveningDigest,
                    back: Some(Box::new(Screen::DigestSettings)),
                },
            ),
        ]);
    } else {
        ui = ui.row(vec![button(
            "Вечерняя: Вкл",
            Action::Toggle {
                setting: Setting::EveningDigest,
                back: Some(Box::new(Screen::DigestSettings)),
            },
        )]);
    }

    Ok(ui.row(nav_row(&Screen::DigestSettings, Screen::Notifications)))
}

async fn digest_view_picker(ctx: &mut Ctx<'_>, page: usize) -> Result<Ui, Fail> {
    let settings = NotificationSettings::from_settings(&ctx.user()?.settings);
    let household_id = ctx.household()?.id;
    let user_id = ctx.user()?.id;
    let all_views = saved_views::list_for_user(&mut *ctx.conn, household_id, user_id).await?;
    let mut compatible = Vec::new();
    for view in all_views {
        if items::is_digest_compatible_view(&mut *ctx.conn, household_id, &view.filter).await? {
            compatible.push(view);
        }
    }

    let (start, end, page, pages) = page_bounds(compatible.len(), u32::try_from(page).unwrap_or(0));
    let current = Screen::DigestViewPicker { page };
    let std_mark = if settings.digest_view_id.is_none() {
        "● "
    } else {
        ""
    };

    let mut ui = Ui::new()
        .heading(current.trail("Вид сводки", None))
        .row(vec![button(
            format!("{std_mark}Стандартная сводка"),
            Action::SetDigestView { view_id: None },
        )]);

    if compatible.is_empty() {
        ui = ui.text("Нет подходящих сохранённых видов.");
    } else {
        for view in &compatible[start..end] {
            let mark = if settings.digest_view_id == Some(view.id) {
                "● "
            } else {
                ""
            };
            ui = ui.row(vec![button(
                format!("{mark}{}", clip(&view.name, 34)),
                Action::SetDigestView {
                    view_id: Some(view.id),
                },
            )]);
        }
    }

    let ui = pager(ui, page, pages, |page| Screen::DigestViewPicker { page });
    Ok(ui.row(nav_row(&current, Screen::DigestSettings)))
}

fn quiet_settings(ctx: &Ctx<'_>) -> Result<Ui, Fail> {
    let settings = NotificationSettings::from_settings(&ctx.user()?.settings);
    let mut ui = Ui::new()
        .heading(Screen::QuietSettings.trail("Тихие часы", None))
        .text(format!(
            "🌙 Тихие часы: {}",
            if settings.quiet_hours_enabled {
                format!("{}–{}", settings.quiet_start, settings.quiet_end)
            } else {
                "выкл".to_owned()
            }
        ));

    if settings.quiet_hours_enabled {
        ui = ui
            .text(format!(
                "🚨 Срочные обходят тихие часы: {}",
                on_off(settings.urgent_bypass_quiet_hours)
            ))
            .row(vec![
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
            .row(vec![button(
                if settings.urgent_bypass_quiet_hours {
                    "🚨 Срочные обходят тихие часы: Выкл"
                } else {
                    "🚨 Срочные обходят тихие часы: Вкл"
                },
                Action::Toggle {
                    setting: Setting::UrgentBypassQuietHours,
                    back: Some(Box::new(Screen::QuietSettings)),
                },
            )])
            .row(vec![button(
                "Выкл",
                Action::Toggle {
                    setting: Setting::QuietHours,
                    back: Some(Box::new(Screen::QuietSettings)),
                },
            )]);
    } else {
        ui = ui.row(vec![button(
            "Вкл",
            Action::Toggle {
                setting: Setting::QuietHours,
                back: Some(Box::new(Screen::QuietSettings)),
            },
        )]);
    }

    Ok(ui.row(nav_row(&Screen::QuietSettings, Screen::Notifications)))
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
    let timezone = if zone.is_empty() {
        None
    } else {
        Some(validate_timezone(zone)?)
    };
    let res = apply_profile_update(
        ctx,
        ProfileUpdate {
            timezone: Some(timezone),
            ..ProfileUpdate::default()
        },
        Screen::Profile,
        Some(ReleaseTrigger::Timezone),
        Some("Часовой пояс обновлён"),
        false,
    )
    .await?;
    if let Err(error) = res {
        return Err(error.into());
    }
    Ok(())
}

async fn update_notifications(
    ctx: &mut Ctx<'_>,
    update: NotificationSettingsUpdate,
    screen: Screen,
    trigger: Option<ReleaseTrigger>,
) -> Result<(), Fail> {
    let res = apply_profile_update(
        ctx,
        ProfileUpdate {
            notifications: Some(update),
            ..ProfileUpdate::default()
        },
        screen,
        trigger,
        None,
        false,
    )
    .await?;
    if let Err(error) = res {
        return Err(error.into());
    }
    Ok(())
}

/// Переключить настройку уведомлений.
pub async fn toggle(ctx: &mut Ctx<'_>, setting: Setting, back: Option<Screen>) -> Result<(), Fail> {
    let current = NotificationSettings::from_settings(&ctx.user()?.settings);
    let (update, default_screen) = match setting {
        Setting::Reminders => (
            NotificationSettingsUpdate {
                reminders_enabled: Some(!current.reminders_enabled),
                ..Default::default()
            },
            Screen::Notifications,
        ),
        Setting::AllDayEve => (
            NotificationSettingsUpdate {
                all_day_eve_enabled: Some(!current.all_day_eve_enabled),
                ..Default::default()
            },
            Screen::ReminderSettings,
        ),
        Setting::OverdueRepeat => (
            NotificationSettingsUpdate {
                overdue_repeat_enabled: Some(!current.overdue_repeat_enabled),
                ..Default::default()
            },
            Screen::OverdueSettings,
        ),
        Setting::Digest => (
            NotificationSettingsUpdate {
                digest_enabled: Some(!current.digest_enabled),
                ..Default::default()
            },
            Screen::Notifications,
        ),
        Setting::DigestScope => (
            NotificationSettingsUpdate {
                digest_scope: Some(match current.digest_scope {
                    DigestScope::All => DigestScope::Mine,
                    DigestScope::Mine => DigestScope::All,
                }),
                ..Default::default()
            },
            Screen::DigestSettings,
        ),
        Setting::DigestSkipEmpty => (
            NotificationSettingsUpdate {
                digest_skip_empty: Some(!current.digest_skip_empty),
                ..Default::default()
            },
            Screen::DigestSettings,
        ),
        Setting::EveningDigest => (
            NotificationSettingsUpdate {
                evening_digest_enabled: Some(!current.evening_digest_enabled),
                ..Default::default()
            },
            Screen::DigestSettings,
        ),
        Setting::Assignment => (
            NotificationSettingsUpdate {
                assignment_enabled: Some(!current.assignment_enabled),
                ..Default::default()
            },
            Screen::Notifications,
        ),
        Setting::QuietHours => (
            NotificationSettingsUpdate {
                quiet_hours_enabled: Some(!current.quiet_hours_enabled),
                ..Default::default()
            },
            Screen::Notifications,
        ),
        Setting::UrgentBypassQuietHours => (
            NotificationSettingsUpdate {
                urgent_bypass_quiet_hours: Some(!current.urgent_bypass_quiet_hours),
                ..Default::default()
            },
            Screen::QuietSettings,
        ),
    };
    let trigger = match setting {
        Setting::QuietHours if current.quiet_hours_enabled => Some(ReleaseTrigger::Disabled),
        Setting::UrgentBypassQuietHours if !current.urgent_bypass_quiet_hours => {
            Some(ReleaseTrigger::UrgentBypass)
        }
        _ => None,
    };
    update_notifications(ctx, update, back.unwrap_or(default_screen), trigger).await
}

/// Выбрать время напоминания (совместимость со старыми токенами `Action::SetLead`).
pub async fn set_lead(ctx: &mut Ctx<'_>, minutes: u16) -> Result<(), Fail> {
    update_notifications(
        ctx,
        NotificationSettingsUpdate {
            lead_minutes: Some(minutes),
            ..Default::default()
        },
        Screen::ReminderOffsets {
            target: ReminderOffsetTarget::Tasks,
        },
        None,
    )
    .await
}

/// Переключить пресет смещения напоминаний для задач или событий.
pub async fn toggle_reminder_offset(
    ctx: &mut Ctx<'_>,
    target: ReminderOffsetTarget,
    minutes: u16,
) -> Result<(), Fail> {
    let screen = Screen::ReminderOffsets { target };
    let res = apply_profile_update_with(
        ctx,
        |fresh| {
            let current = NotificationSettings::from_settings(&fresh.settings);
            let update = match target {
                ReminderOffsetTarget::Tasks => {
                    let mut list = current.effective_task_offsets();
                    if let Some(pos) = list.iter().position(|&value| value == minutes) {
                        if list.len() <= 1 {
                            return ProfileUpdatePlan::Noop {
                                toast: Some("Должно остаться хотя бы одно смещение"),
                                banner: Some("Должно остаться хотя бы одно смещение."),
                            };
                        }
                        list.remove(pos);
                    } else {
                        if list.len() >= MAX_REMINDER_OFFSETS {
                            return ProfileUpdatePlan::Noop {
                                toast: None,
                                banner: Some("Сначала уберите одно из трёх смещений."),
                            };
                        }
                        list.push(minutes);
                    }
                    NotificationSettingsUpdate {
                        task_reminder_offsets: Some(list),
                        ..Default::default()
                    }
                }
                ReminderOffsetTarget::Events => {
                    let mut list = current.event_reminder_offsets.clone();
                    if list.is_empty() {
                        list.push(minutes);
                    } else if let Some(pos) = list.iter().position(|&value| value == minutes) {
                        list.remove(pos);
                    } else {
                        if list.len() >= MAX_REMINDER_OFFSETS {
                            return ProfileUpdatePlan::Noop {
                                toast: None,
                                banner: Some("Сначала уберите одно из трёх смещений."),
                            };
                        }
                        list.push(minutes);
                    }
                    NotificationSettingsUpdate {
                        event_reminder_offsets: Some(list),
                        ..Default::default()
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
        false,
    )
    .await?;
    if let Err(error) = res {
        return Err(error.into());
    }
    Ok(())
}

/// Сбросить смещения событий к наследованию от задач (`[]`).
pub async fn reset_event_offsets(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    update_notifications(
        ctx,
        NotificationSettingsUpdate {
            event_reminder_offsets: Some(Vec::new()),
            ..Default::default()
        },
        Screen::ReminderOffsets {
            target: ReminderOffsetTarget::Events,
        },
        None,
    )
    .await
}

/// Задать минимальный приоритет задач для напоминаний.
pub async fn set_reminder_min_priority(
    ctx: &mut Ctx<'_>,
    priority: ReminderMinPriority,
) -> Result<(), Fail> {
    update_notifications(
        ctx,
        NotificationSettingsUpdate {
            reminder_min_priority: Some(priority),
            ..Default::default()
        },
        Screen::ReminderSettings,
        None,
    )
    .await
}

/// Задать интервал повтора просроченных задач.
pub async fn set_overdue_repeat_hours(ctx: &mut Ctx<'_>, hours: u16) -> Result<(), Fail> {
    update_notifications(
        ctx,
        NotificationSettingsUpdate {
            overdue_repeat_hours: Some(hours),
            ..Default::default()
        },
        Screen::OverdueSettings,
        None,
    )
    .await
}

/// Задать максимальное число повторов просроченных задач.
pub async fn set_overdue_repeat_max(ctx: &mut Ctx<'_>, max: u8) -> Result<(), Fail> {
    update_notifications(
        ctx,
        NotificationSettingsUpdate {
            overdue_repeat_max: Some(max),
            ..Default::default()
        },
        Screen::OverdueSettings,
        None,
    )
    .await
}

/// Задать минимальный приоритет задач для повторов просроченных.
pub async fn set_overdue_min_priority(
    ctx: &mut Ctx<'_>,
    priority: ReminderMinPriority,
) -> Result<(), Fail> {
    update_notifications(
        ctx,
        NotificationSettingsUpdate {
            overdue_min_priority: Some(priority),
            ..Default::default()
        },
        Screen::OverdueSettings,
        None,
    )
    .await
}

/// Выбрать сохранённый вид для утренней/ручной сводки (`None` — стандартная сводка).
pub async fn set_digest_view(ctx: &mut Ctx<'_>, view_id: Option<Uuid>) -> Result<(), Fail> {
    if let Some(id) = view_id {
        let household_id = ctx.household()?.id;
        let user_id = ctx.user()?.id;
        let view =
            match saved_views::get_visible(&mut *ctx.conn, household_id, id, Some(user_id)).await {
                Ok(view) => view,
                Err(DomainError::NotFound) => {
                    ctx.banner("Этот вид больше недоступен.");
                    return ctx.present(Screen::DigestViewPicker { page: 0 }).await;
                }
                Err(error) => return Err(error.into()),
            };
        if !items::is_digest_compatible_view(&mut *ctx.conn, household_id, &view.filter).await? {
            ctx.banner("Этот вид не подходит для сводки.");
            return ctx.present(Screen::DigestViewPicker { page: 0 }).await;
        }
    }
    update_notifications(
        ctx,
        NotificationSettingsUpdate {
            digest_view_id: Some(view_id),
            ..Default::default()
        },
        Screen::DigestSettings,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_banner_formats_urgent_bypass_and_other_triggers() {
        let mut settings = NotificationSettings::default();
        assert_eq!(
            release_banner(ReleaseTrigger::UrgentBypass, &settings, 1),
            "Срочные обходят тихие часы — накопилось 1 уведомление — ниже"
        );
        assert_eq!(
            release_banner(ReleaseTrigger::UrgentBypass, &settings, 2),
            "Срочные обходят тихие часы — накопилось 2 уведомления — ниже"
        );
        assert_eq!(
            release_banner(ReleaseTrigger::UrgentBypass, &settings, 5),
            "Срочные обходят тихие часы — накопилось 5 уведомлений — ниже"
        );

        assert_eq!(
            release_banner(ReleaseTrigger::Boundaries, &settings, 2),
            "Тихие часы: 22:00–08:00. Накопилось 2 уведомления — ниже"
        );
        assert_eq!(
            release_banner(ReleaseTrigger::Timezone, &settings, 1),
            "Часовой пояс обновлён. Накопилось 1 уведомление — ниже"
        );

        settings.quiet_hours_enabled = false;
        assert_eq!(
            release_banner(ReleaseTrigger::Disabled, &settings, 3),
            "Тихие часы выключены. Накопилось 3 уведомления — ниже"
        );
    }
}
