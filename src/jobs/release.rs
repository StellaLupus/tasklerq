//! Двухфазный сервис выпуска и переноса отложенных уведомлений после правки настроек.
//!
//! Используется и Telegram-ботом (двухфазно, чтобы показать экран с баннером
//! между `prepare_settings_reconcile` и `commit_settings_reconcile`), и HTTP API
//! (однофазной обёрткой `reconcile_settings_change`).
//!
//! ## Порядок блокировок
//! Вызывающая сторона обязана захватить `delivery::recipient_lock(tx, user_id)`
//! **до** `users FOR UPDATE` и до вызова функций этого модуля. Сам модуль не
//! блокирует таблицу `users`, сохраняя строгий порядок `recipient_lock` →
//! `users FOR UPDATE` на всех путях правки настроек.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use sqlx::PgConnection;
use uuid::Uuid;

use super::batch::{self, PreparedRelease};
use super::quiet::{quiet_end_at, resolved_timezone};
use crate::domain::settings::NotificationSettings;

/// Снимок настроек уведомлений и часового пояса получателя до или после правки.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsSnapshot {
    pub settings: NotificationSettings,
    pub timezone: Tz,
}

impl SettingsSnapshot {
    /// Собрать снимок из уже разобранных настроек и часового пояса.
    pub fn new(settings: NotificationSettings, timezone: Tz) -> Self {
        Self { settings, timezone }
    }

    /// Собрать снимок из сырых полей пользователя и часового пояса пространства.
    pub fn from_user(
        user_settings: &serde_json::Value,
        user_timezone: Option<&str>,
        household_timezone: Option<&str>,
    ) -> Self {
        Self {
            settings: NotificationSettings::from_settings(user_settings),
            timezone: resolved_timezone(user_timezone, household_timezone),
        }
    }
}

/// Какой режим выпуска выбран по диффу настроек `(before, after)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileKind {
    /// Выпускать нечего (возможен перенос `deferred` на новый `quiet_end`).
    None,
    /// Полный ручной выпуск всех отложенных уведомлений и сводки.
    Manual,
    /// Выпуск только срочных отложенных уведомлений (без сводки).
    UrgentBypass,
}

/// Внутренний план действий по диффу `(before, after)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReconcilePlan {
    NoOp,
    ManualRelease,
    UrgentBypass { retarget_end: Option<DateTime<Utc>> },
    RetargetOnly { end: DateTime<Utc> },
}

/// Вычислить план согласования отложенных доставок по диффу `(before, after)`.
fn plan_reconcile(
    before: &SettingsSnapshot,
    after: &SettingsSnapshot,
    now: DateTime<Utc>,
) -> ReconcilePlan {
    let quiet_or_tz_changed = before.settings.quiet_hours_enabled
        != after.settings.quiet_hours_enabled
        || before.settings.quiet_start != after.settings.quiet_start
        || before.settings.quiet_end != after.settings.quiet_end
        || before.timezone != after.timezone;
    let bypass_enabled_now =
        !before.settings.urgent_bypass_quiet_hours && after.settings.urgent_bypass_quiet_hours;

    if !quiet_or_tz_changed && !bypass_enabled_now {
        return ReconcilePlan::NoOp;
    }

    match quiet_end_at(now, after.timezone, &after.settings) {
        None => {
            if quiet_or_tz_changed {
                ReconcilePlan::ManualRelease
            } else {
                ReconcilePlan::NoOp
            }
        }
        Some(end) => {
            if bypass_enabled_now {
                ReconcilePlan::UrgentBypass {
                    retarget_end: quiet_or_tz_changed.then_some(end),
                }
            } else {
                ReconcilePlan::RetargetOnly { end }
            }
        }
    }
}

/// Результат первой фазы согласования настроек уведомлений.
///
/// До вызова [`commit_settings_reconcile`] ничего не ставится в outbox:
/// вызывающая сторона может прочитать [`released_count`] и [`kind`] для
/// отображения баннера, а затем зафиксировать выпуск в той же транзакции.
pub struct PreparedSettingsReconcile {
    user_id: Uuid,
    kind: ReconcileKind,
    release: Option<PreparedRelease>,
    retarget_end: Option<DateTime<Utc>>,
}

impl PreparedSettingsReconcile {
    /// Число уведомлений, которые будут выпущены (без сводки), для баннера.
    pub fn released_count(&self) -> usize {
        self.release
            .as_ref()
            .map_or(0, PreparedRelease::notifications)
    }

    /// Нет уведомлений к выпуску (без учёта сводки).
    pub fn is_empty(&self) -> bool {
        self.released_count() == 0
    }

    /// Выбранный режим выпуска (`None`, `Manual` или `UrgentBypass`).
    pub fn kind(&self) -> ReconcileKind {
        self.kind
    }
}

/// Первая фаза согласования отложенных доставок после сохранения настроек.
///
/// Предполагает, что вызывающая сторона уже держит `delivery::recipient_lock`
/// для `user_id` и уже записала состояние `after` в `users` в этой транзакции.
pub async fn prepare_settings_reconcile(
    conn: &mut PgConnection,
    user_id: Uuid,
    before: &SettingsSnapshot,
    after: &SettingsSnapshot,
    now: DateTime<Utc>,
) -> Result<PreparedSettingsReconcile, sqlx::Error> {
    match plan_reconcile(before, after, now) {
        ReconcilePlan::NoOp => Ok(PreparedSettingsReconcile {
            user_id,
            kind: ReconcileKind::None,
            release: None,
            retarget_end: None,
        }),
        ReconcilePlan::ManualRelease => {
            let release = batch::prepare_release(conn, user_id, now).await?;
            Ok(PreparedSettingsReconcile {
                user_id,
                kind: ReconcileKind::Manual,
                release: Some(release),
                retarget_end: None,
            })
        }
        ReconcilePlan::UrgentBypass { retarget_end } => {
            let release = batch::prepare_urgent_bypass_release(conn, user_id, now).await?;
            Ok(PreparedSettingsReconcile {
                user_id,
                kind: ReconcileKind::UrgentBypass,
                release: Some(release),
                retarget_end,
            })
        }
        ReconcilePlan::RetargetOnly { end } => Ok(PreparedSettingsReconcile {
            user_id,
            kind: ReconcileKind::None,
            release: None,
            retarget_end: Some(end),
        }),
    }
}

/// Вторая фаза согласования: поставить выпуск в outbox и перенести оставшиеся
/// `deferred`-доставки на новый конец тихих часов (если нужно).
///
/// При одновременном `UrgentBypass` и сдвиге тихих часов сначала коммитится
/// `UrgentBypass` (переводя срочные доставки в `sent`), а затем переносится
/// только оставшийся `pending AND deferred` хвост.
pub async fn commit_settings_reconcile(
    conn: &mut PgConnection,
    prepared: PreparedSettingsReconcile,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if let Some(release) = prepared.release {
        batch::commit_release(&mut *conn, release, now).await?;
    }
    if let Some(end) = prepared.retarget_end {
        batch::postpone_deferred_for_user(&mut *conn, prepared.user_id, end, now).await?;
    }
    Ok(())
}

/// Однофазная обёртка (`prepare` + `commit`) для путей без промежуточного экрана
/// (например, HTTP `PATCH /api/v1/members/{id}/notifications`).
///
/// Возвращает число выпущенных уведомлений (без сводки). Предполагает, что
/// вызывающая сторона уже держит `delivery::recipient_lock` для `user_id`.
pub async fn reconcile_settings_change(
    conn: &mut PgConnection,
    user_id: Uuid,
    before: &SettingsSnapshot,
    after: &SettingsSnapshot,
    now: DateTime<Utc>,
) -> Result<usize, sqlx::Error> {
    let prepared = prepare_settings_reconcile(&mut *conn, user_id, before, after, now).await?;
    let count = prepared.released_count();
    commit_settings_reconcile(conn, prepared, now).await?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn utc(year: i32, month: u32, day: u32, hour: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, hour, min, 0)
            .single()
            .expect("valid utc")
    }

    fn snapshot(
        quiet_enabled: bool,
        start: &str,
        end: &str,
        bypass: bool,
        tz: Tz,
    ) -> SettingsSnapshot {
        SettingsSnapshot::new(
            NotificationSettings {
                quiet_hours_enabled: quiet_enabled,
                quiet_start: start.into(),
                quiet_end: end.into(),
                urgent_bypass_quiet_hours: bypass,
                ..NotificationSettings::default()
            },
            tz,
        )
    }

    #[test]
    fn unrelated_settings_edit_is_noop() {
        let now = utc(2026, 4, 10, 23, 0);
        let before = snapshot(true, "22:00", "08:00", false, chrono_tz::UTC);
        let mut after = before.clone();
        after.settings.digest_skip_empty = true;
        after.settings.lead_minutes = 60;

        assert_eq!(plan_reconcile(&before, &after, now), ReconcilePlan::NoOp);
    }

    #[test]
    fn disabling_urgent_bypass_alone_is_noop() {
        let now = utc(2026, 4, 10, 23, 0);
        let before = snapshot(true, "22:00", "08:00", true, chrono_tz::UTC);
        let after = snapshot(true, "22:00", "08:00", false, chrono_tz::UTC);

        assert_eq!(plan_reconcile(&before, &after, now), ReconcilePlan::NoOp);
    }

    #[test]
    fn enabling_urgent_bypass_during_quiet_hours_triggers_urgent_bypass_only() {
        let now = utc(2026, 4, 10, 23, 0);
        let before = snapshot(true, "22:00", "08:00", false, chrono_tz::UTC);
        let after = snapshot(true, "22:00", "08:00", true, chrono_tz::UTC);

        assert_eq!(
            plan_reconcile(&before, &after, now),
            ReconcilePlan::UrgentBypass { retarget_end: None }
        );
    }

    #[test]
    fn enabling_urgent_bypass_outside_quiet_hours_is_noop() {
        let now = utc(2026, 4, 10, 12, 0);
        let before = snapshot(true, "22:00", "08:00", false, chrono_tz::UTC);
        let after = snapshot(true, "22:00", "08:00", true, chrono_tz::UTC);

        assert_eq!(plan_reconcile(&before, &after, now), ReconcilePlan::NoOp);
    }

    #[test]
    fn multi_field_disable_quiet_and_enable_bypass_triggers_single_manual_release() {
        let now = utc(2026, 4, 10, 23, 0);
        let before = snapshot(true, "22:00", "08:00", false, chrono_tz::UTC);
        let after = snapshot(false, "22:00", "08:00", true, chrono_tz::UTC);

        assert_eq!(
            plan_reconcile(&before, &after, now),
            ReconcilePlan::ManualRelease
        );
    }

    #[test]
    fn multi_field_shift_quiet_out_and_enable_bypass_triggers_single_manual_release() {
        let now = utc(2026, 4, 10, 6, 0);
        let before = snapshot(true, "22:00", "08:00", false, chrono_tz::UTC);
        let after = snapshot(true, "22:00", "05:00", true, chrono_tz::UTC);

        assert_eq!(
            plan_reconcile(&before, &after, now),
            ReconcilePlan::ManualRelease
        );
    }

    #[test]
    fn multi_field_shift_quiet_still_quiet_and_enable_bypass_triggers_bypass_then_retarget() {
        let now = utc(2026, 4, 10, 6, 0);
        let before = snapshot(true, "22:00", "08:00", false, chrono_tz::UTC);
        let after = snapshot(true, "22:00", "09:00", true, chrono_tz::UTC);

        assert_eq!(
            plan_reconcile(&before, &after, now),
            ReconcilePlan::UrgentBypass {
                retarget_end: Some(utc(2026, 4, 10, 9, 0)),
            }
        );
    }

    #[test]
    fn shifting_quiet_end_while_still_quiet_without_bypass_only_retargets() {
        let now = utc(2026, 4, 10, 6, 0);
        let before = snapshot(true, "22:00", "08:00", false, chrono_tz::UTC);
        let after = snapshot(true, "22:00", "09:00", false, chrono_tz::UTC);

        assert_eq!(
            plan_reconcile(&before, &after, now),
            ReconcilePlan::RetargetOnly {
                end: utc(2026, 4, 10, 9, 0),
            }
        );
    }

    #[test]
    fn timezone_change_leaving_quiet_hours_triggers_manual_release() {
        // 03:00 UTC = 06:00 Moscow (quiet), 10:00 Vladivostok (not quiet).
        let now = utc(2026, 4, 10, 3, 0);
        let before = snapshot(true, "22:00", "08:00", false, chrono_tz::Europe::Moscow);
        let after = snapshot(true, "22:00", "08:00", false, chrono_tz::Asia::Vladivostok);

        assert_eq!(
            plan_reconcile(&before, &after, now),
            ReconcilePlan::ManualRelease
        );
    }
}
