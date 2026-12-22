//! Типы идентичности: приглашения, аудит и уведомления об изменении состава.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

use super::models::{ActorType, Household, User, UserRole};

/// Тип события аудита.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "audit_event_type", rename_all = "snake_case")]
pub enum AuditEventType {
    /// Household создан.
    HouseholdCreated,
    /// Участник присоединился.
    MemberJoined,
    /// Участник вышел.
    MemberLeft,
    /// Участника удалили.
    MemberRemoved,
    /// Изменена роль.
    RoleChanged,
    /// Приглашение создано.
    InviteCreated,
    /// Приглашение использовано.
    InviteUsed,
    /// Приглашение отозвано.
    InviteRevoked,
    /// API-токен выпущен.
    TokenCreated,
    /// API-токен отозван.
    TokenRevoked,
    /// Отказ аутентификации.
    AuthFailed,
    /// Сработал rate limit.
    RateLimited,
    /// Ответ LLM не прошёл валидацию.
    LlmValidationFailed,
    /// За окно накопилось больше отказов аутентификации webhook, чем порог.
    AuthFailureThresholdExceeded,
    /// Household удалён.
    HouseholdDeleted,
    /// Household выгружен в файл.
    HouseholdExported,
    /// Вход администратора в консоль.
    AdminLogin,
    /// Неудачная попытка входа в консоль.
    AdminLoginFailed,
    /// Неверный setup-код консоли.
    AdminSetupCodeFailed,
    /// Учётная запись администратора создана.
    AdminAccountCreated,
    /// Пароль администратора изменён.
    AdminPasswordChanged,
    /// Выпущена ссылка восстановления доступа.
    AdminRecoveryIssued,
    /// Настройка изменена в консоли.
    AdminSettingChanged,
    /// Telegram привязан к учётной записи администратора.
    AdminTelegramLinked,
    /// Привязка Telegram к учётной записи администратора снята.
    AdminTelegramUnlinked,
    /// Выпущена ссылка-claim владельца.
    OwnerClaimIssued,
    /// Выпущена ссылка привязки Telegram к администратору.
    AdminTelegramLinkIssued,
}

impl AuditEventType {
    /// Значение в базе и JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HouseholdCreated => "household_created",
            Self::MemberJoined => "member_joined",
            Self::MemberLeft => "member_left",
            Self::MemberRemoved => "member_removed",
            Self::RoleChanged => "role_changed",
            Self::InviteCreated => "invite_created",
            Self::InviteUsed => "invite_used",
            Self::InviteRevoked => "invite_revoked",
            Self::TokenCreated => "token_created",
            Self::TokenRevoked => "token_revoked",
            Self::AuthFailed => "auth_failed",
            Self::RateLimited => "rate_limited",
            Self::LlmValidationFailed => "llm_validation_failed",
            Self::AuthFailureThresholdExceeded => "auth_failure_threshold_exceeded",
            Self::HouseholdDeleted => "household_deleted",
            Self::HouseholdExported => "household_exported",
            Self::AdminLogin => "admin_login",
            Self::AdminLoginFailed => "admin_login_failed",
            Self::AdminSetupCodeFailed => "admin_setup_code_failed",
            Self::AdminAccountCreated => "admin_account_created",
            Self::AdminPasswordChanged => "admin_password_changed",
            Self::AdminRecoveryIssued => "admin_recovery_issued",
            Self::AdminSettingChanged => "admin_setting_changed",
            Self::AdminTelegramLinked => "admin_telegram_linked",
            Self::AdminTelegramUnlinked => "admin_telegram_unlinked",
            Self::OwnerClaimIssued => "owner_claim_issued",
            Self::AdminTelegramLinkIssued => "admin_telegram_link_issued",
        }
    }

    /// События, которые владелец видит в разделе «Журнал».
    pub const MEMBERSHIP: [Self; 9] = [
        Self::HouseholdCreated,
        Self::MemberJoined,
        Self::MemberLeft,
        Self::MemberRemoved,
        Self::RoleChanged,
        Self::InviteCreated,
        Self::InviteUsed,
        Self::InviteRevoked,
        Self::HouseholdDeleted,
    ];
}

/// Событие аудита.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct AuditEvent {
    /// Идентификатор.
    pub id: Uuid,
    /// Household; `None` для системных событий.
    pub household_id: Option<Uuid>,
    /// Пользователь-актор.
    pub actor_user_id: Option<Uuid>,
    /// Тип актора: источник действия.
    pub actor_type: ActorType,
    /// Тип события.
    pub event_type: AuditEventType,
    /// Данные без секретов.
    pub payload: serde_json::Value,
    /// Время события.
    pub created_at: DateTime<Utc>,
}

/// Приглашение без хеша кода.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Invite {
    /// Идентификатор.
    pub id: Uuid,
    /// Household.
    pub household_id: Uuid,
    /// Роль приглашённого.
    pub role: UserRole,
    /// Кто создал приглашение.
    pub created_by_user_id: Option<Uuid>,
    /// Срок действия.
    pub expires_at: DateTime<Utc>,
    /// Кто использовал приглашение.
    pub used_by_user_id: Option<Uuid>,
    /// Когда использовано.
    pub used_at: Option<DateTime<Utc>>,
    /// Когда отозвано.
    pub revoked_at: Option<DateTime<Utc>>,
    /// Время создания.
    pub created_at: DateTime<Utc>,
}

/// Новый участник из Telegram.
#[derive(Debug, Clone)]
pub struct NewMember {
    /// Telegram user id.
    pub telegram_user_id: i64,
    /// Telegram chat id.
    pub telegram_chat_id: i64,
    /// Отображаемое имя.
    pub display_name: String,
    /// Telegram username.
    pub username: Option<String>,
}

/// Уведомление об изменении состава, которое отправит Telegram-слой.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MembershipNotice {
    /// Получатель.
    pub recipient_user_id: Uuid,
    /// Чат получателя.
    pub chat_id: i64,
    /// Содержание.
    pub kind: NoticeKind,
}

/// Содержание уведомления об изменении состава.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NoticeKind {
    /// Владельцу: новый участник присоединился.
    MemberJoined {
        /// Имя участника.
        display_name: String,
    },
    /// Владельцу: участник вышел.
    MemberLeft {
        /// Имя участника.
        display_name: String,
    },
    /// Участнику: доступ прекращён. Сообщение не раскрывает данные household.
    AccessRevoked,
    /// Новому владельцу: ему передано владение.
    OwnershipReceived,
    /// Участникам: household удалён.
    HouseholdDeleted {
        /// Название household.
        household_name: String,
    },
}

/// Результат присоединения к household.
#[derive(Debug, Clone)]
pub struct Joined {
    /// Household.
    pub household: Household,
    /// Новый участник.
    pub user: User,
    /// Уведомления владельцу.
    pub notices: Vec<MembershipNotice>,
}

/// Результат онбординга.
#[derive(Debug, Clone)]
pub struct Onboarded {
    /// Household.
    pub household: Household,
    /// Пользователь.
    pub user: User,
    /// `false`, если пользователь уже состоял в household (повторный шаг или
    /// владелец, добавленный администратором).
    pub created: bool,
}

/// Результат изменения состава household.
#[derive(Debug, Clone, Default)]
pub struct MembershipChange {
    /// Уведомления, которые нужно отправить.
    pub notices: Vec<MembershipNotice>,
    /// Сколько элементов потеряло исполнителя.
    pub unassigned_items: u64,
}

/// Совпадает ли подтверждение с названием household.
///
/// Пробелы по краям ввода не учитываются; регистр и остальные символы важны.
pub fn confirmation_matches(name: &str, confirmation: &str) -> bool {
    confirmation.trim() == name
}

#[cfg(test)]
mod tests {
    use super::{AuditEventType, confirmation_matches};

    #[test]
    fn household_name_confirmation_trims_surrounding_spaces_only() {
        assert!(confirmation_matches("Семья", "  Семья \n"));
        assert!(!confirmation_matches("Семья", "Семья 2"));
        assert!(!confirmation_matches("Семья", "семья"));
        assert!(!confirmation_matches("Семья", ""));
    }

    #[test]
    fn admin_audit_event_names_match_the_database_enum() {
        let expected = [
            (AuditEventType::HouseholdExported, "household_exported"),
            (AuditEventType::AdminLogin, "admin_login"),
            (AuditEventType::AdminLoginFailed, "admin_login_failed"),
            (
                AuditEventType::AdminSetupCodeFailed,
                "admin_setup_code_failed",
            ),
            (AuditEventType::AdminAccountCreated, "admin_account_created"),
            (
                AuditEventType::AdminPasswordChanged,
                "admin_password_changed",
            ),
            (AuditEventType::AdminRecoveryIssued, "admin_recovery_issued"),
            (AuditEventType::AdminSettingChanged, "admin_setting_changed"),
            (AuditEventType::AdminTelegramLinked, "admin_telegram_linked"),
            (
                AuditEventType::AdminTelegramUnlinked,
                "admin_telegram_unlinked",
            ),
            (AuditEventType::OwnerClaimIssued, "owner_claim_issued"),
            (
                AuditEventType::AdminTelegramLinkIssued,
                "admin_telegram_link_issued",
            ),
        ];

        for (event_type, name) in expected {
            assert_eq!(event_type.as_str(), name);
        }
    }

    #[test]
    fn link_issuance_events_are_excluded_from_membership_journal() {
        assert!(!AuditEventType::MEMBERSHIP.contains(&AuditEventType::OwnerClaimIssued));
        assert!(!AuditEventType::MEMBERSHIP.contains(&AuditEventType::AdminTelegramLinkIssued));
    }
}
