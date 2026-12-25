//! Логика бота: разбор обновлений, навигация и действия.
//!
//! Обработка одного обновления выполняется в транзакции воркера и не вызывает
//! Telegram API: экраны и уведомления попадают в `outbox` вместе с доменными
//! эффектами, поэтому действие и его отображение фиксируются атомарно. Только
//! быстрый ответ на callback (`answerCallbackQuery`) возвращается наружу и
//! отправляется после коммита.

pub(crate) mod additions;
mod admin;
mod agenda;
mod bulk;
pub(crate) mod capture;
mod card;
mod forms;
pub mod model;
pub mod notify;
mod onboarding;
mod routing;
mod screens;
mod settings;
mod shopping;
mod shopping_manage;
mod views;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use futures_util::future::BoxFuture;
use sqlx::PgConnection;

use crate::config::{TenancyConfig, TenancyMode};
use crate::domain::error::DomainError;
use crate::domain::identity::{MembershipChange, MembershipNotice, NoticeKind};
use crate::domain::models::{Actor, Household, User};
use crate::domain::recurrence::parse_timezone;
use crate::jobs::digest;
use crate::llm::LlmHandle;
use crate::rate_limit::RateLimiter;
use crate::security_audit::Audit;
use crate::storage::repositories::{households, users};

use super::callbacks::{self, Consumed, NewToken, Scope};
use super::outbox::{self, Outgoing, Placement};
use super::rich::{self, Block, Button, Span};
use super::ru;
use super::update::{Incoming, Sender};
use super::views::{self as view_store, Lookup};
use model::{Action, Screen, Ui};

/// Часовой пояс, если ни у пользователя, ни у household его нет.
const FALLBACK_TIMEZONE: &str = "Europe/Moscow";

/// Класс advisory-блокировки первичной выдачи носителя клавиатуры в
/// двухкомпонентном пространстве ключей.
///
/// Не пересекается с `DRAFT_LOCK_CLASS` (`"DRAF"`) и
/// `INSTALLATION_LOCK_CLASS` (`"TLRQ"`).
const KEYBOARD_LOCK_CLASS: i32 = 0x4B45_5942; // "KEYB"

/// Ответ на устаревшую версию элемента: показывается актуальное состояние.
pub(super) const CHANGED_STATE_MESSAGE: &str =
    "Данные уже изменились. Показываю актуальное состояние.";

/// Ответ на нажатие кнопки.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// Идентификатор callback-запроса.
    pub query_id: String,
    /// Текст всплывающего уведомления.
    pub text: Option<String>,
    /// Показать окно вместо короткой подсказки.
    pub alert: bool,
}

/// Результат обработки обновления.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Ответ на callback-запрос, который нужно отправить после коммита.
    pub answer: Option<Answer>,
}

/// Адресат экрана, показываемого вне обработки его обновления.
#[derive(Debug, Clone, Copy)]
pub struct Recipient<'a> {
    /// Участник.
    pub user: &'a User,
    /// Его household.
    pub household: &'a Household,
    /// Чат, куда выводится экран.
    pub chat_id: i64,
}

/// Бот: настройки, не зависящие от обновления.
#[derive(Debug, Clone)]
pub struct Bot {
    /// Имя бота для ссылок-приглашений.
    pub username: String,
    /// Свободный текст уходит на разбор, только если в снимке есть цепочка.
    pub llm: Option<LlmHandle>,
    /// Политика размещения инсталляции; влияет на первый контакт.
    pub tenancy: TenancyConfig,
    /// Журнал событий безопасности, которые откатываются вместе с шагом.
    audit: Option<Audit>,
    /// Лимит запросов восстановления доступа через `/admin`.
    recovery_limit: Arc<RateLimiter<i64>>,
}

/// Сбой обработки: инфраструктурный (повторить) или объяснимый пользователю.
#[derive(Debug)]
pub enum Fail {
    /// Ошибка базы данных: транзакция откатывается, обновление повторяется.
    Infra(sqlx::Error),
    /// Ожидаемая ситуация: показывается пользователю. Эффекты шага,
    /// завершившегося так, откатываются (см. [`Ctx::in_step`]).
    User(String),
}

impl From<sqlx::Error> for Fail {
    fn from(error: sqlx::Error) -> Self {
        Self::Infra(error)
    }
}

impl From<DomainError> for Fail {
    fn from(error: DomainError) -> Self {
        match error {
            DomainError::Database(error) => Self::Infra(error),
            DomainError::Validation(_) => {
                Self::User("Не получилось сохранить: проверьте введённые данные.".into())
            }
            DomainError::NotFound => Self::User("Не нашёл это — возможно, оно уже удалено.".into()),
            DomainError::Forbidden(_) => Self::User("Недостаточно прав для этого действия.".into()),
            DomainError::Conflict { .. } => Self::User(CHANGED_STATE_MESSAGE.into()),
        }
    }
}

/// Баннер над экраном: сообщение и необязательные кнопки.
///
/// Показывается при ближайшей отрисовке и нигде не сохраняется: это ответ на
/// только что выполненное действие, а не часть экрана.
#[derive(Debug, Clone, PartialEq)]
pub struct Banner {
    /// Текст сообщения.
    pub text: String,
    /// Ряды кнопок под сообщением.
    pub rows: Vec<Vec<Button<Action>>>,
}

impl Banner {
    /// Баннер только с текстом.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            rows: Vec::new(),
        }
    }

    /// Баннер с кнопками в одном ряду.
    pub fn with_buttons(text: impl Into<String>, buttons: Vec<Button<Action>>) -> Self {
        Self::with_button_rows(text, vec![buttons])
    }

    /// Баннер с явными рядами кнопок: «Открыть» можно вынести последним рядом.
    pub fn with_button_rows(text: impl Into<String>, rows: Vec<Vec<Button<Action>>>) -> Self {
        Self {
            text: text.into(),
            rows: rows.into_iter().filter(|row| !row.is_empty()).collect(),
        }
    }

    /// Блоки баннера: жирный абзац и, если кнопки есть, их ряды.
    fn blocks(self) -> Vec<Block<Action>> {
        let mut blocks = vec![Block::Paragraph(vec![Span::bold(self.text)])];
        blocks.extend(self.rows.into_iter().map(Block::Buttons));
        blocks
    }

    /// Поставить баннер первым блоком экрана.
    fn prepend_to(self, ui: &mut Ui) {
        ui.blocks.splice(0..0, self.blocks());
    }

    /// Сколько символов HTML займёт баннер над экраном.
    pub(crate) fn html_len(&self) -> usize {
        let mut ui = Ui::new();
        self.clone().prepend_to(&mut ui);
        let token = format!("t:{}", "0".repeat(16));
        let tokens = vec![token; ui.button_count()];
        rich::render(&ui, &tokens).html.chars().count()
    }
}

/// Состояние контекста на начало шага: нужно, чтобы вернуть его при откате.
struct StepGuard {
    user: Option<User>,
    household: Option<Household>,
    tz: Tz,
}

/// Контекст обработки одного обновления.
pub struct Ctx<'a> {
    /// Соединение внутри транзакции воркера.
    pub conn: &'a mut PgConnection,
    /// Момент обработки.
    pub now: DateTime<Utc>,
    /// Имя бота.
    pub bot_username: &'a str,
    /// Чат.
    pub chat_id: i64,
    /// Отправитель.
    pub sender: Sender,
    /// Участник household, если он есть.
    pub user: Option<User>,
    /// Household участника.
    pub household: Option<Household>,
    /// Часовой пояс отображения.
    pub tz: Tz,
    /// Подсказка для ответа на callback.
    pub toast: Option<(String, bool)>,
    /// Сообщение и кнопки над следующим экраном.
    pub banner: Option<Banner>,
    /// Правило видимости для следующего экрана. Обработчик выставляет его до
    /// вызова [`Ctx::present`]/[`Ctx::show`]; по умолчанию — [`Placement::Visible`].
    pub placement: Placement,
    /// Перед первым экраном участника поставить носитель клавиатуры.
    pub carrier_pending: bool,
    /// Свободный текст уходит на разбор в LLM.
    pub llm_capture: bool,
    /// Политика размещения инсталляции.
    pub tenancy: TenancyConfig,
    /// Журнал событий безопасности; `None` в тестах без пула.
    pub audit: Option<&'a Audit>,
    /// Лимит запросов `/admin` на аккаунт администратора.
    pub recovery_limit: Arc<RateLimiter<i64>>,
}

impl Ctx<'_> {
    /// Участник; для экранов, недоступных без household.
    pub fn user(&self) -> Result<&User, Fail> {
        self.user
            .as_ref()
            .ok_or_else(|| Fail::User("Сначала создайте пространство: отправьте /start.".into()))
    }

    /// Household участника.
    pub fn household(&self) -> Result<&Household, Fail> {
        self.household
            .as_ref()
            .ok_or_else(|| Fail::User("Сначала создайте пространство: отправьте /start.".into()))
    }

    /// Проверить, что отправитель — владелец household.
    pub fn require_owner(&self) -> Result<(), Fail> {
        if self.actor()?.is_owner() {
            Ok(())
        } else {
            Err(Fail::User("Это доступно только владельцу.".into()))
        }
    }

    /// Актор доменных операций.
    pub fn actor(&self) -> Result<Actor, Fail> {
        let user = self.user()?;
        Ok(Actor::user(user.id, user.role))
    }

    /// Показать короткое уведомление в ответ на нажатие.
    pub fn toast(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), false));
    }

    /// Показать уведомление окном.
    pub fn alert(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), true));
    }

    /// Строка над экраном: сообщение об ошибке или результате.
    pub fn banner(&mut self, text: impl Into<String>) {
        self.banner = Some(Banner::text(text));
    }

    /// Баннер с кнопками над экраном.
    pub fn banner_with(&mut self, text: impl Into<String>, buttons: Vec<Button<Action>>) {
        self.banner = Some(Banner::with_buttons(text, buttons));
    }

    /// Баннер с явными рядами кнопок над экраном.
    pub fn banner_rows(&mut self, text: impl Into<String>, rows: Vec<Vec<Button<Action>>>) {
        self.banner = Some(Banner::with_button_rows(text, rows));
    }

    /// Показать экран: собрать, выпустить токены и поставить в outbox.
    ///
    /// Экран строится раньше постановки носителя, чтобы ошибка `Fail::User`
    /// (в том числе в [`Bot::present_to`] без savepoint) не оставляла
    /// осиротевший носитель в `outbox`.
    ///
    /// Если отправитель — участник household, носитель встаёт перед экраном с
    /// [`Placement::Fresh`] в двух случаях:
    /// - явно выставлен [`Ctx::carrier_pending`] и экран — `Menu` или `Welcome`;
    /// - у чата ещё нет записанного `keyboard_message_id` и нет ожидающего
    ///   носителя в `outbox` (под транзакционной advisory-блокировкой чата).
    ///
    /// Экраны онбординга без участника флаг не сбрасывают и носитель не ставят.
    pub async fn present(&mut self, screen: Screen) -> Result<(), Fail> {
        let ui = screens::build(self, &screen).await?;
        if self.user.is_some() {
            let enqueue_carrier =
                if self.carrier_pending && matches!(screen, Screen::Menu | Screen::Welcome) {
                    true
                } else if view_store::keyboard_message_id(&mut *self.conn, self.chat_id)
                    .await?
                    .is_none()
                {
                    let chat_hash = (self.chat_id ^ (self.chat_id >> 32)) as i32;
                    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
                        .bind(KEYBOARD_LOCK_CLASS)
                        .bind(chat_hash)
                        .execute(&mut *self.conn)
                        .await?;
                    // Порядок проверок важен под `READ COMMITTED`: `deliver_one`
                    // атомарно переводит носитель в `sent` и записывает
                    // `keyboard_message_id`. Если сначала проверить отсутствие
                    // `pending` (снимок S1), то уже доставленный носитель
                    // гарантированно виден во втором запросе (S2 >= S1).
                    !outbox::has_pending_keyboard(&mut *self.conn, self.chat_id).await?
                        && view_store::keyboard_message_id(&mut *self.conn, self.chat_id)
                            .await?
                            .is_none()
                } else {
                    false
                };
            if enqueue_carrier {
                outbox::enqueue(
                    &mut *self.conn,
                    self.chat_id,
                    &Outgoing::Keyboard {
                        html: rich::escape(ru::KEYBOARD_CARRIER_TEXT),
                        rows: keyboard_rows(),
                    },
                    None,
                    self.now,
                )
                .await?;
                self.placement = Placement::Fresh;
                self.carrier_pending = false;
            }
        }
        self.show(&screen, ui).await
    }

    /// Показать готовый экран. `screen` запоминается для перерисовки.
    pub async fn show(&mut self, screen: &Screen, mut ui: Ui) -> Result<(), Fail> {
        if let Some(banner) = self.banner.take() {
            banner.prepend_to(&mut ui);
        }
        let html = self.render(&ui, Scope::Screen, self.now).await?;
        let state = to_json(&screen.persisted())?;
        let key = state
            .get("t")
            .and_then(|key| key.as_str())
            .unwrap_or("screen")
            .to_owned();
        // Экран ставится в очередь раньше записи `telegram_views`: этот
        // порядок блокировок общий с воркером доставки, иначе возможен клинч.
        outbox::enqueue_screen(
            &mut *self.conn,
            self.chat_id,
            &key,
            &state,
            html,
            self.placement,
            self.now,
        )
        .await?;
        Ok(())
    }

    /// Выпустить токены и собрать HTML.
    async fn render(
        &mut self,
        ui: &Ui,
        scope: Scope,
        issued_at: DateTime<Utc>,
    ) -> Result<String, Fail> {
        let household_id = self.household.as_ref().map(|household| household.id);
        Ok(issue_and_render(
            &mut *self.conn,
            self.sender.id,
            household_id,
            ui,
            scope,
            issued_at,
        )
        .await?)
    }

    /// Поставить обычное сообщение чата (ответ без кнопок).
    pub async fn say(&mut self, text: &str) -> Result<(), Fail> {
        outbox::enqueue(
            &mut *self.conn,
            self.chat_id,
            &Outgoing::Message {
                html: rich::escape(text),
                rich: false,
                delete_after: None,
                disable_preview: false,
                replaces: Vec::new(),
            },
            None,
            self.now,
        )
        .await?;
        Ok(())
    }

    /// Перерисовать текущий экран чата (или меню).
    pub async fn refresh(&mut self) -> Result<(), Fail> {
        let screen = match view_store::get(&mut *self.conn, self.chat_id).await? {
            Some(view) => serde_json::from_value::<Screen>(view.state).unwrap_or(Screen::Menu),
            None => Screen::Menu,
        };
        if self.user.is_none() {
            return forms::start_onboarding(self).await;
        }
        // Пользователь, которого администратор только что назначил владельцем,
        // не должен видеть сохранённый экран первого контакта.
        if matches!(screen, Screen::FirstContact(_)) {
            return self.present(Screen::Menu).await;
        }
        // Онбординг мог остаться открытым, когда отправитель уже стал
        // участником: `start_onboarding` закроет форму и покажет меню.
        if matches!(screen, Screen::Form) && forms::onboarding_is_open(self).await? {
            return forms::start_onboarding(self).await;
        }
        self.present(screen).await
    }

    /// Оповестить участников об изменении состава household.
    pub async fn deliver_notices(&mut self, change: &MembershipChange) -> Result<(), Fail> {
        self.deliver_notice_list(&change.notices).await
    }

    /// Оповестить получателей из списка.
    pub async fn deliver_notice_list(&mut self, notices: &[MembershipNotice]) -> Result<(), Fail> {
        for notice in notices {
            let text = match &notice.kind {
                NoticeKind::MemberJoined { display_name } => {
                    format!("К вам присоединился(-ась) {display_name}.")
                }
                NoticeKind::MemberLeft { display_name } => {
                    format!("{display_name} вышел(-ла) из пространства.")
                }
                NoticeKind::AccessRevoked => {
                    "Ваш доступ к семейному пространству прекращён.".to_owned()
                }
                NoticeKind::OwnershipReceived => {
                    "Вам передано владение пространством: теперь вы управляете участниками."
                        .to_owned()
                }
                NoticeKind::HouseholdDeleted { household_name } => {
                    format!("Пространство «{household_name}» удалено владельцем.")
                }
            };
            outbox::enqueue(
                &mut *self.conn,
                notice.chat_id,
                &Outgoing::Message {
                    html: rich::escape(&text),
                    rich: false,
                    delete_after: None,
                    disable_preview: false,
                    replaces: Vec::new(),
                },
                None,
                self.now,
            )
            .await?;
        }
        Ok(())
    }
}

/// Выпустить токены для кнопок экрана и собрать HTML.
///
/// Токены создаются «задним числом» от `issued_at`, поэтому уведомление,
/// запланированное на завтра, не получит просроченные кнопки.
pub async fn issue_and_render(
    conn: &mut PgConnection,
    telegram_user_id: i64,
    household_id: Option<uuid::Uuid>,
    ui: &Ui,
    scope: Scope,
    issued_at: DateTime<Utc>,
) -> Result<String, sqlx::Error> {
    let specs: Vec<NewToken> = ui
        .actions()
        .into_iter()
        .map(|action| {
            Ok(NewToken {
                telegram_user_id,
                household_id,
                scope,
                action: action.name(),
                payload: to_json(action)?,
                version: action.version(),
            })
        })
        .collect::<Result<_, sqlx::Error>>()?;
    let tokens = callbacks::issue_many(conn, &specs, issued_at).await?;
    Ok(rich::render(ui, &tokens).html)
}

impl Bot {
    /// Создать бота. По умолчанию используется боевой режим `single`;
    /// сервис выставляет его явно из конфигурации, тесты — через
    /// [`Bot::with_tenancy`] или [`Bot::with_tenancy_config`].
    pub fn new(username: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            llm: None,
            tenancy: TenancyConfig {
                mode: TenancyMode::Single,
                bootstrap_owner: None,
            },
            audit: None,
            recovery_limit: Arc::new(RateLimiter::with_window(
                admin::RECOVERY_REQUESTS_PER_HOUR,
                admin::RECOVERY_WINDOW_SECONDS,
            )),
        }
    }

    /// Показать экран пользователю вне обработки его обновления: так воркер
    /// разбора заменяет «Разбираю…» карточкой черновика. Экран попадает в
    /// `outbox` в транзакции вызывающего; ожидаемые отказы (например, чужой
    /// экран) не считаются сбоем и только пишутся в журнал.
    pub async fn present_to(
        &self,
        conn: &mut PgConnection,
        now: DateTime<Utc>,
        to: Recipient<'_>,
        screen: Screen,
        banner: Option<Banner>,
    ) -> Result<(), sqlx::Error> {
        let mut ctx = self.context(conn, now, to, banner.clone());
        match ctx.present(screen).await {
            Ok(()) => Ok(()),
            Err(Fail::Infra(error)) => Err(error),
            Err(Fail::User(reason)) => {
                tracing::debug!(%reason, "screen could not be presented to the user");
                let mut ctx = self.context(conn, now, to, banner);
                match ctx.present(Screen::Menu).await {
                    Ok(()) => Ok(()),
                    Err(Fail::Infra(error)) => Err(error),
                    Err(Fail::User(reason)) => {
                        tracing::debug!(%reason, "menu could not be presented to the user");
                        Ok(())
                    }
                }
            }
        }
    }

    /// Открыть редактор нового элемента с исходным текстом: так заканчивается
    /// разбор, который не удался или недоступен. Редактор ставится в `outbox` в
    /// транзакции вызывающего.
    pub async fn present_quick_add(
        &self,
        conn: &mut PgConnection,
        now: DateTime<Utc>,
        to: Recipient<'_>,
        text: &str,
        banner: Option<String>,
    ) -> Result<(), sqlx::Error> {
        let mut ctx = self.context(conn, now, to, banner.map(Banner::text));
        match forms::quick_add(&mut ctx, text).await {
            Ok(()) => Ok(()),
            Err(Fail::Infra(error)) => Err(error),
            Err(Fail::User(_)) => {
                tracing::debug!("quick add form could not be presented to the user");
                Ok(())
            }
        }
    }

    fn context<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        now: DateTime<Utc>,
        to: Recipient<'_>,
        banner: Option<Banner>,
    ) -> Ctx<'a> {
        let Recipient {
            user,
            household,
            chat_id,
        } = to;
        Ctx {
            conn,
            now,
            bot_username: &self.username,
            chat_id,
            sender: Sender {
                id: user.telegram_user_id,
                display_name: user.display_name.clone(),
                username: user.username.clone(),
            },
            user: Some(user.clone()),
            household: Some(household.clone()),
            tz: display_timezone(Some(user), Some(household)),
            toast: None,
            banner,
            placement: Placement::Visible,
            carrier_pending: false,
            llm_capture: self.llm_capture(),
            tenancy: self.tenancy,
            audit: self.audit.as_ref(),
            recovery_limit: Arc::clone(&self.recovery_limit),
        }
    }

    /// Задать снимок LLM: по нему обработка обновления решает, ставить ли
    /// задание разбора и показывать ли подсказки для LLM.
    #[must_use]
    pub fn with_llm(mut self, llm: LlmHandle) -> Self {
        self.llm = Some(llm);
        self
    }

    /// Разбор свободного текста включён в текущем снимке.
    fn llm_capture(&self) -> bool {
        self.llm
            .as_ref()
            .is_some_and(|llm| llm.load().chain().is_some())
    }

    /// Задать режим размещения инсталляции, сохранив `bootstrap_owner`.
    #[must_use]
    pub fn with_tenancy(mut self, mode: TenancyMode) -> Self {
        self.tenancy.mode = mode;
        self
    }

    /// Задать полную политику размещения из конфигурации.
    #[must_use]
    pub fn with_tenancy_config(mut self, config: TenancyConfig) -> Self {
        self.tenancy = config;
        self
    }

    /// Записывать события безопасности, которые нельзя сохранить в
    /// откатываемой транзакции (например, отказ по лимиту приглашений).
    #[must_use]
    pub fn with_audit(mut self, audit: Audit) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Обработать обновление. Вызывать в транзакции; при `Err` её нужно
    /// откатить и повторить обновление позже.
    pub async fn handle(
        &self,
        conn: &mut PgConnection,
        incoming: Incoming,
        now: DateTime<Utc>,
    ) -> Result<Outcome, sqlx::Error> {
        let (chat_id, sender) = match &incoming {
            Incoming::Text {
                chat_id, sender, ..
            }
            | Incoming::Callback {
                chat_id, sender, ..
            } => (*chat_id, sender.clone()),
        };

        // Входящий текст удаляется первой строкой обновления, до обработчика и
        // вне savepoint шага: удаление доставляется раньше экрана, а отказ шага
        // его не отменяет. Откат всей транзакции убирает и удаление.
        if let Incoming::Text { message_id, .. } = &incoming {
            outbox::enqueue(
                conn,
                chat_id,
                &Outgoing::Delete {
                    message_id: *message_id,
                    cleanup: false,
                },
                Some(&delete_dedupe_key(chat_id, *message_id)),
                now,
            )
            .await?;
        }

        let user = users::find_active_by_telegram(&mut *conn, sender.id)
            .await
            .map_err(into_sqlx)?;
        let household = match &user {
            Some(user) => Some(
                households::get(&mut *conn, user.household_id)
                    .await
                    .map_err(into_sqlx)?,
            ),
            None => None,
        };
        let tz = display_timezone(user.as_ref(), household.as_ref());

        let mut ctx = Ctx {
            conn,
            now,
            bot_username: &self.username,
            chat_id,
            sender,
            user,
            household,
            tz,
            toast: None,
            banner: None,
            placement: Placement::Visible,
            carrier_pending: false,
            llm_capture: self.llm_capture(),
            tenancy: self.tenancy,
            audit: self.audit.as_ref(),
            recovery_limit: Arc::clone(&self.recovery_limit),
        };

        let query_id = match &incoming {
            Incoming::Callback { query_id, .. } => Some(query_id.clone()),
            Incoming::Text { .. } => None,
        };
        let result = match incoming {
            Incoming::Text { text, .. } => {
                ctx.in_step(move |ctx| Box::pin(async move { on_text(ctx, &text).await }))
                    .await
            }
            Incoming::Callback {
                message_id, data, ..
            } => on_callback(&mut ctx, message_id, &data).await,
        };

        match result {
            Ok(()) => {}
            Err(Fail::Infra(error)) => return Err(error),
            Err(Fail::User(message)) => recover(&mut ctx, message, query_id.is_some()).await?,
        }

        let answer = query_id.map(|query_id| {
            let (text, alert) = match ctx.toast.take() {
                Some((text, alert)) => (Some(text), alert),
                None => (None, false),
            };
            Answer {
                query_id,
                text,
                alert,
            }
        });
        Ok(Outcome { answer })
    }
}

/// Сериализовать значение для хранения. Ошибка не прячется в `Null`: иначе
/// кнопка или форма молча «пропадали» бы, а сбой не попадал в журнал.
pub(super) fn to_json<T: serde::Serialize>(value: &T) -> Result<serde_json::Value, sqlx::Error> {
    serde_json::to_value(value).map_err(|error| sqlx::Error::Encode(Box::new(error)))
}

pub(super) fn into_sqlx(error: DomainError) -> sqlx::Error {
    match error {
        DomainError::Database(error) => error,
        other => sqlx::Error::Protocol(format!("unexpected domain error: {other}")),
    }
}

/// Часовой пояс отображения: личный, затем пояс household.
pub fn display_timezone(user: Option<&User>, household: Option<&Household>) -> Tz {
    user.and_then(|user| user.timezone.as_deref())
        .or_else(|| household.map(|household| household.timezone.as_str()))
        .and_then(|name| parse_timezone(name).ok())
        .unwrap_or_else(|| parse_timezone(FALLBACK_TIMEZONE).unwrap_or(chrono_tz::UTC))
}

/// Объяснить пользователю ошибку и показать актуальный экран.
async fn recover(ctx: &mut Ctx<'_>, message: String, callback: bool) -> Result<(), sqlx::Error> {
    // Эффекты неудавшегося шага уже откатаны savepoint-ом, транзакция жива.
    if callback {
        ctx.toast = Some((message.clone(), false));
    } else {
        ctx.banner = Some(Banner::text(message));
    }
    match ctx.refresh().await {
        Ok(()) => Ok(()),
        Err(Fail::Infra(error)) => Err(error),
        Err(Fail::User(_)) => Ok(()),
    }
}

async fn on_text(ctx: &mut Ctx<'_>, text: &str) -> Result<(), Fail> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(());
    }

    // Нажатие кнопки reply-клавиатуры приходит обычным текстом с её подписью:
    // это путь `/menu` без нового носителя, а не ввод пользователя. Совпадение
    // точное, с эмодзи: «Меню» без эмодзи остаётся обычным текстом.
    if text == ru::MENU_BUTTON {
        return open_menu(ctx, false).await;
    }

    // «☀️ Сводка» — вторая кнопка той же клавиатуры. Без household это обычный
    // текст: у онбординга клавиатуры нет.
    if text == ru::DIGEST_KEYBOARD_BUTTON && ctx.user.is_some() && ctx.household.is_some() {
        return request_digest(ctx).await;
    }

    if let Some((command, argument)) = parse_command(text) {
        return on_command(ctx, &command, argument).await;
    }

    match view_store::conversation(&mut *ctx.conn, ctx.chat_id, ctx.now).await? {
        Lookup::Active(conversation) if conversation.telegram_user_id == ctx.sender.id => {
            match forms::parse(conversation.data) {
                Some(form) => return forms::on_text(ctx, form, text).await,
                None => {
                    view_store::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
                    return ctx.present(Screen::Menu).await;
                }
            }
        }
        Lookup::Expired(_) => return forms::expired(ctx).await,
        _ => {}
    }

    if ctx.user.is_none() {
        return forms::start_onboarding(ctx).await;
    }

    let screen = active_screen(ctx).await?;
    let route = routing::route(ctx, &screen).await?;
    match route {
        routing::TextRoute::Search => forms::search(ctx, text, screen).await,
        // Формы уже нет: экран редактора, конструктора или выбора остался от истёкшей формы.
        routing::TextRoute::EditorBlocked
        | routing::TextRoute::EditorField
        | routing::TextRoute::FilterQuery
        | routing::TextRoute::FilterSaveName
        | routing::TextRoute::FilterBlocked
        | routing::TextRoute::BulkBlocked
        | routing::TextRoute::ShoppingTextField => forms::expired(ctx).await,
        routing::TextRoute::ShoppingBlocked => shopping_manage::text_blocked(ctx, screen).await,
        routing::TextRoute::TaskList { list_id, .. } => parse_text(ctx, text, Some(list_id)).await,
        routing::TextRoute::ShoppingList {
            list_id,
            direct: true,
            ..
        } => parse_shopping_text(ctx, text, list_id).await,
        routing::TextRoute::ShoppingList { direct: false, .. }
        | routing::TextRoute::Menu
        | routing::TextRoute::General => parse_text(ctx, text, None).await,
    }
}

/// Активный экран чата; без сохранённого состояния — меню.
async fn active_screen(ctx: &mut Ctx<'_>) -> Result<Screen, Fail> {
    Ok(view_store::get(&mut *ctx.conn, ctx.chat_id)
        .await?
        .and_then(|view| serde_json::from_value::<Screen>(view.state).ok())
        .unwrap_or(Screen::Menu))
}

/// Разбор текста или быстрая форма, если разбор выключен.
async fn parse_text(
    ctx: &mut Ctx<'_>,
    text: &str,
    default_list_id: Option<uuid::Uuid>,
) -> Result<(), Fail> {
    if ctx.llm_capture {
        capture::intake(ctx, text, default_list_id).await
    } else {
        forms::quick_add_in_list(ctx, text, default_list_id).await
    }
}

/// Текст на экране покупок: прямое добавление в этот список.
///
/// Без LLM текст делится по запятым и переводам строк без задания разбора.
async fn parse_shopping_text(
    ctx: &mut Ctx<'_>,
    text: &str,
    list_id: uuid::Uuid,
) -> Result<(), Fail> {
    if ctx.llm_capture {
        capture::intake_direct(ctx, text, list_id).await
    } else {
        capture::intake_split(ctx, text, list_id).await
    }
}

impl<'a> Ctx<'a> {
    /// Выполнить шаг обработки в savepoint.
    ///
    /// При `Fail::User` записи шага (включая очередь `outbox`) откатываются, а
    /// сведения об участнике в контексте возвращаются к прежним: пользователь
    /// видит объяснение, а не половину действия. Транзакция остаётся рабочей —
    /// в том числе после ошибки на стороне PostgreSQL. При `Fail::Infra`
    /// откатывается вся транзакция воркера, поэтому savepoint не трогается.
    ///
    /// Единственная точка входа: шаг нельзя начать и забыть завершить.
    ///
    /// Инвариант: механизм отката `SAVEPOINT bot_step` и восстановления
    /// контекста при `Fail::User` проверен напрямую в
    /// `tests/integration/telegram_steps.rs`; текущие действия бота не пишут в
    /// БД до возврата `Fail::User`, поэтому отдельный сквозной тест через
    /// `Bot::handle` не требуется.
    pub async fn in_step<F>(&mut self, run: F) -> Result<(), Fail>
    where
        F: for<'c> FnOnce(&'c mut Ctx<'a>) -> BoxFuture<'c, Result<(), Fail>>,
    {
        sqlx::query("SAVEPOINT bot_step")
            .execute(&mut *self.conn)
            .await?;
        let before = StepGuard {
            user: self.user.clone(),
            household: self.household.clone(),
            tz: self.tz,
        };
        let result = run(self).await;
        match &result {
            Err(Fail::Infra(_)) => {}
            Err(Fail::User(_)) => {
                sqlx::query("ROLLBACK TO SAVEPOINT bot_step")
                    .execute(&mut *self.conn)
                    .await?;
                sqlx::query("RELEASE SAVEPOINT bot_step")
                    .execute(&mut *self.conn)
                    .await?;
                self.user = before.user;
                self.household = before.household;
                self.tz = before.tz;
            }
            Ok(()) => {
                sqlx::query("RELEASE SAVEPOINT bot_step")
                    .execute(&mut *self.conn)
                    .await?;
            }
        }
        result
    }

    /// Открыть меню или предложить онбординг (в отличие от [`Ctx::refresh`],
    /// не возвращается на сохранённый экран).
    async fn menu_or_onboarding(&mut self) -> Result<(), Fail> {
        if self.user.is_none() {
            forms::start_onboarding(self).await
        } else {
            self.present(Screen::Menu).await
        }
    }
}

/// Раскладка постоянной reply-клавиатуры: один ряд с меню и сводкой.
///
/// Единственное место, где строится раскладка носителя: подписи уходят в
/// `reply_markup.keyboard`, доставка от слоя бота не зависит.
fn keyboard_rows() -> Vec<Vec<String>> {
    vec![vec![
        ru::MENU_BUTTON.to_owned(),
        ru::DIGEST_KEYBOARD_BUTTON.to_owned(),
    ]]
}

/// Ключ удаления входящего сообщения.
///
/// Страховка от двойной постановки: одно сообщение удаляется не больше раза.
/// Дубли обновлений отсекаются по `update_id`, а `message_id` уникален в чате и
/// не переиспользуется, поэтому ключ защищает от повторной записи удаления.
fn delete_dedupe_key(chat_id: i64, message_id: i64) -> String {
    format!("delete:{chat_id}:{message_id}")
}

fn parse_command(text: &str) -> Option<(String, &str)> {
    let rest = text.strip_prefix('/')?;
    let (command, argument) = match rest.split_once(char::is_whitespace) {
        Some((command, argument)) => (command, argument.trim()),
        None => (rest, ""),
    };
    let command = command.split('@').next().unwrap_or(command).to_lowercase();
    Some((command, argument))
}

/// Открыть главное меню, а без household — онбординг: общий путь `/menu` и
/// нажатия кнопки клавиатуры. Форма очищается, экран всегда приходит заново.
/// `carrier` — ставить ли перед экраном носитель клавиатуры: `/menu` ставит,
/// нажатие кнопки — нет (носитель уже в чате).
async fn open_menu(ctx: &mut Ctx<'_>, carrier: bool) -> Result<(), Fail> {
    ctx.placement = Placement::Fresh;
    view_store::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
    if carrier {
        ctx.carrier_pending = true;
    }
    ctx.menu_or_onboarding().await
}

/// Нажатие «☀️ Сводка»: закрыть форму и выпустить сводку по запросу в
/// транзакции обработчика. Новый носитель и экран не ставятся: текст кнопки
/// удаляет общий механизм обработанных входящих, сводка приходит своим
/// сообщением.
///
/// `None` от [`digest::request_manual_in_conn`] означает, что получатель
/// недоступен или его сейчас держит планировщик. Тогда сводка не ставится:
/// повтор создаст новую запись, а спека не просит отдельного сообщения об
/// ошибке. Текст кнопки уже удалён общим механизмом.
async fn request_digest(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    view_store::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
    let user_id = ctx.user()?.id;
    let _ = digest::request_manual_in_conn(&mut *ctx.conn, user_id, ctx.now).await?;
    Ok(())
}

async fn on_command(ctx: &mut Ctx<'_>, command: &str, argument: &str) -> Result<(), Fail> {
    match command {
        "start" => {
            // `/start` (включая онбординг и `/start <code>`) возвращает окно
            // даже если якорь удалён у пользователя.
            ctx.placement = Placement::Fresh;
            // Носитель встаёт перед первым экраном участника; экраны
            // онбординга флаг не тратят (см. `Ctx::present`).
            ctx.carrier_pending = true;
            onboarding::on_start(ctx, argument).await
        }
        "menu" => open_menu(ctx, true).await,
        "cancel" => {
            view_store::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
            ctx.banner("Действие отменено.");
            ctx.menu_or_onboarding().await
        }
        "settings" => {
            ctx.user()?;
            view_store::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
            ctx.present(Screen::Settings).await
        }
        "help" => {
            ctx.say(HELP).await?;
            Ok(())
        }
        "admin" => admin::on_admin(ctx).await,
        _ => unknown_command(ctx).await,
    }
}

/// Ответ на неизвестную команду: баннер и актуальный экран.
///
/// `/admin` от непривязанного аккаунта обязан отвечать ровно так же, поэтому
/// эта ветка и скрытая команда идут через одну функцию.
pub(super) async fn unknown_command(ctx: &mut Ctx<'_>) -> Result<(), Fail> {
    ctx.banner(UNKNOWN_COMMAND);
    ctx.refresh().await
}

const UNKNOWN_COMMAND: &str = "Не знаю такой команды. Отправьте /help, чтобы увидеть список.";

const HELP: &str = "Я помогаю вести задачи и покупки всей семьёй.\n\n\
Напишите, что нужно сделать: с включённым разбором я разделю текст на задачи и покупки и покажу черновик, а без разбора или когда разбор не удался открою редактор с этим текстом в названии.\n\n\
По экранам можно ходить кнопками «⬅️ Назад» и «🏠 Меню» внутри сообщений; хлебные крошки в заголовке показывают путь.\n\n\
Ваши сообщения я удаляю из чата после обработки. Кнопка «🏠 Меню» внизу, под полем ввода, возвращает меню вниз чата — как /start или /menu; кнопка «☀️ Сводка» рядом с ней присылает сводку на сегодня по запросу.\n\n\
/menu — главное меню\n\
/settings — настройки\n\
/cancel — отменить текущее действие\n\
/help — эта справка";

async fn on_callback(ctx: &mut Ctx<'_>, message_id: i64, data: &str) -> Result<(), Fail> {
    let active_id = view_store::get(&mut *ctx.conn, ctx.chat_id)
        .await?
        .and_then(|view| view.message_id);
    // Кнопка на самом якоре правит его на месте при любом исходе нажатия:
    // повтор, устаревший токен или невалидный payload не должны прислать
    // второй экран и удалить якорь, на который смотрит пользователь. Кнопки
    // уведомлений с якорем не совпадают и остаются `visible`.
    if active_id == Some(message_id) {
        ctx.placement = Placement::InPlace;
    }

    let consumed = callbacks::consume(&mut *ctx.conn, data, ctx.sender.id, ctx.now).await?;
    let expired = matches!(consumed, Consumed::Expired(_));
    let token = match consumed {
        Consumed::Valid(token) => token,
        Consumed::Replayed(scope) => {
            ctx.toast("Это действие уже выполнено.");
            return refresh_unless_notice(ctx, scope).await;
        }
        Consumed::Expired(token) => {
            // «🗑 Убрать» выполняется и после истечения токена: удалить своё
            // сообщение безопасно (design 0017, решение 1). Касание строки
            // сводки по истёкшему токену не меняет задачу, а перерисовывает
            // сводку с новыми токенами (0019, решение 2): сводка живёт до 47
            // часов, а токены — 24. Остальные истёкшие действия ведут себя как
            // раньше. Проверки household и чужого токена ниже действуют и для
            // этих исключений.
            let keep = token.scope == Scope::Notice
                && matches!(
                    serde_json::from_value::<Action>(token.payload.clone()),
                    Ok(Action::NoticeClose | Action::DigestToggle { .. })
                );
            if keep {
                token
            } else {
                ctx.toast("Это действие устарело. Открываю актуальный экран.");
                return refresh_unless_notice(ctx, token.scope).await;
            }
        }
        Consumed::Foreign => {
            ctx.alert("Эта кнопка предназначена другому пользователю.");
            return Ok(());
        }
        Consumed::Unknown => {
            ctx.toast("Это действие уже неактуально.");
            return ctx.refresh().await;
        }
    };

    // Кнопка уведомления не правит якорь на месте, даже если её сообщение
    // совпало с активным: уведомление не является экраном навигации. После
    // `consume` экран открывается как `visible`; повтор и просрочка выше
    // остаются прежними.
    if token.scope == Scope::Notice {
        ctx.placement = Placement::Visible;
    }

    // Токен действует только пока пользователь состоит в том же household.
    let current_household = ctx.household.as_ref().map(|household| household.id);
    if token.household_id != current_household {
        ctx.toast("Это действие уже неактуально.");
        return ctx.refresh().await;
    }

    // Кнопка заменённого сообщения экрана не выполняется: пользователь видит
    // актуальный экран в активном сообщении. Кнопка на самом якоре правит его
    // на месте, даже если якорь засыпан уведомлением.
    if token.scope == Scope::Screen
        && let Some(active_id) = active_id
        && active_id != message_id
    {
        ctx.toast("Это сообщение устарело. Показываю актуальный экран.");
        return ctx.refresh().await;
    }

    let Ok(action) = serde_json::from_value::<Action>(token.payload) else {
        ctx.toast("Это действие уже неактуально.");
        return ctx.refresh().await;
    };
    // Действующий токен уже потреблён: откат действия его не возвращает
    // (истёкший «🗑 Убрать» не потребляется и повторное нажатие безопасно:
    // удаление идемпотентно по ключу).
    ctx.in_step(|ctx| Box::pin(run_action(ctx, message_id, action, expired)))
        .await
}

/// Кнопка уведомления не должна перерисовывать экран навигации.
async fn refresh_unless_notice(ctx: &mut Ctx<'_>, scope: Scope) -> Result<(), Fail> {
    if scope == Scope::Notice {
        Ok(())
    } else {
        ctx.refresh().await
    }
}

async fn run_action(
    ctx: &mut Ctx<'_>,
    message_id: i64,
    action: Action,
    expired: bool,
) -> Result<(), Fail> {
    match action {
        Action::Go { to } => {
            if !matches!(to, Screen::Form) {
                view_store::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
            }
            ctx.present(to).await
        }
        Action::Refresh => ctx.refresh().await,

        Action::OnboardZone { zone } => onboarding::choose_zone(ctx, &zone).await,

        Action::Complete {
            item_id,
            version,
            back,
        } => card::complete(ctx, item_id, version, back).await,
        Action::Reopen {
            item_id,
            version,
            back,
            completion_id,
        } => card::reopen(ctx, item_id, version, completion_id, back).await,
        Action::Undo { item_id, back } => card::undo(ctx, item_id, back).await,
        Action::DeleteAsk { item_id, back } => card::delete_ask(ctx, item_id, back).await,
        Action::DeleteDo { item_id, back } => card::delete_do(ctx, item_id, back).await,
        Action::DeleteUndo { item_id, back } => card::delete_undo(ctx, item_id, back).await,

        Action::Add {
            list_id,
            kind,
            back,
        } => forms::start_new_editor(ctx, list_id, kind, back).await,
        Action::Edit { item_id, back } => forms::start_editor(ctx, item_id, back).await,
        Action::DueSet {
            item_id,
            version,
            due,
            back,
        } => card::set_due(ctx, item_id, version, due, back).await,
        Action::DueText {
            item_id,
            version,
            back,
        } => forms::start_due_text(ctx, item_id, version, back).await,
        Action::Form { act } => forms::on_action(ctx, act).await,

        Action::ClearAsk {
            list_id,
            from_lists,
        } => shopping::clear_ask(ctx, list_id, from_lists).await,
        Action::ClearDo {
            list_id,
            from_lists,
        } => shopping::clear_do(ctx, list_id, from_lists).await,
        Action::ClearUndo {
            list_id,
            item_ids,
            from_lists,
        } => shopping::clear_undo(ctx, list_id, &item_ids, from_lists).await,
        Action::DuplicateIncrease {
            item_id,
            version,
            quantity,
            rest,
            draft_id,
            created_ids,
        } => {
            shopping::duplicate_increase(
                ctx,
                item_id,
                version,
                quantity,
                rest,
                draft_id,
                created_ids,
            )
            .await
        }
        Action::AddedUndo { item_ids, draft_id } => {
            shopping::added_undo(ctx, &item_ids, draft_id).await
        }
        Action::ManualEntry { text } => {
            view_store::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
            forms::quick_add(ctx, &text).await
        }
        Action::DuplicateSeparate {
            list_id,
            title,
            quantity,
            unit,
            rest,
            draft_id,
            created_ids,
        } => {
            shopping::duplicate_separate(
                ctx,
                list_id,
                title,
                quantity,
                unit,
                rest,
                draft_id,
                created_ids,
            )
            .await
        }

        Action::SearchStart => forms::start_search(ctx).await,
        Action::FilterOpen {
            filter,
            back,
            editing_view_id,
            start_save,
        } => views::open_filter(ctx, *filter, back, editing_view_id, start_save).await,
        Action::Filter { act } => views::on_filter_action(ctx, act).await,
        Action::ViewDeleteDo { view_id } => views::delete_do(ctx, view_id).await,
        Action::BulkStart { source, back } => bulk::start(ctx, source, back).await,
        Action::Bulk(act) => bulk::on_action(ctx, act).await,
        Action::BulkUndo {
            bulk_operation_id,
            back,
        } => bulk::undo(ctx, bulk_operation_id, back).await,
        Action::RenameStart => forms::start_rename(ctx).await,
        Action::LeadStart { target } => forms::start_lead(ctx, target).await,
        Action::TimeStart { field } => forms::start_time(ctx, field).await,
        Action::HouseholdDeleteStart => forms::start_delete_household(ctx).await,

        Action::SetTimezone { zone } => settings::set_timezone(ctx, &zone).await,
        Action::Toggle { setting, back } => {
            Box::pin(settings::toggle(ctx, setting, back.map(|s| *s))).await
        }
        Action::SetLead { minutes } => Box::pin(settings::set_lead(ctx, minutes)).await,
        Action::ToggleReminderOffset { target, minutes } => {
            Box::pin(settings::toggle_reminder_offset(ctx, target, minutes)).await
        }
        Action::ResetEventOffsets => Box::pin(settings::reset_event_offsets(ctx)).await,
        Action::SetReminderMinPriority { priority } => {
            Box::pin(settings::set_reminder_min_priority(ctx, priority)).await
        }
        Action::SetOverdueRepeatHours { hours } => {
            Box::pin(settings::set_overdue_repeat_hours(ctx, hours)).await
        }
        Action::SetOverdueRepeatMax { max } => {
            Box::pin(settings::set_overdue_repeat_max(ctx, max)).await
        }
        Action::SetOverdueMinPriority { priority } => {
            Box::pin(settings::set_overdue_min_priority(ctx, priority)).await
        }
        Action::SetDigestView { view_id } => {
            Box::pin(settings::set_digest_view(ctx, view_id)).await
        }
        Action::InviteCreate => settings::invite_create(ctx).await,
        Action::InviteRevoke { invite_id } => settings::invite_revoke(ctx, invite_id).await,
        Action::RevokeToken { token_id } => settings::revoke_token(ctx, token_id).await,
        Action::IssueHaToken => settings::issue_ha_token(ctx).await,
        Action::DismissSecret => settings::dismiss_secret(ctx, message_id).await,
        Action::MemberRemoveAsk { user_id } => settings::member_remove_ask(ctx, user_id).await,
        Action::MemberRemove { user_id } => settings::member_remove(ctx, user_id).await,
        Action::TransferAsk { user_id } => settings::transfer_ask(ctx, user_id).await,
        Action::Transfer { user_id } => settings::transfer(ctx, user_id).await,
        Action::LeaveAsk => settings::leave_ask(ctx).await,
        Action::Leave => settings::leave(ctx).await,

        Action::Snooze {
            item_id,
            until,
            version,
        } => notify::snooze(ctx, message_id, item_id, until, version).await,
        Action::NoticeComplete { item_id, version } => {
            notify::complete(ctx, message_id, item_id, version).await
        }
        Action::NoticeOpen { item_id } => notify::open(ctx, message_id, item_id).await,
        Action::NoticeClose => notify::close(ctx, message_id).await,
        Action::NoticeMove { item_id } => notify::event_due(ctx, item_id).await,
        Action::NoticeUndo { item_id } => notify::undo(ctx, message_id, item_id).await,
        Action::DigestToggle {
            delivery_id,
            item_id,
            version,
        } => {
            if expired {
                // Истёкший токен: задачу не трогаем, перерисовываем сводку с
                // новыми токенами (0019, решение 2).
                notify::digest_refresh(ctx, message_id, delivery_id).await
            } else {
                notify::digest_toggle(ctx, message_id, delivery_id, item_id, version).await
            }
        }
        Action::DigestMore { view_id, fallback } => {
            view_store::clear_conversation(&mut *ctx.conn, ctx.chat_id).await?;
            notify::digest_more(ctx, view_id, *fallback).await
        }

        Action::BatchPage { batch_id, page } => {
            notify::batch_page(ctx, message_id, batch_id, page).await
        }
        Action::BatchComplete {
            batch_id,
            item_id,
            version,
        } => notify::batch_complete(ctx, message_id, batch_id, item_id, version).await,
        Action::BatchSnooze {
            batch_id,
            item_id,
            version,
        } => notify::batch_snooze(ctx, message_id, batch_id, item_id, version).await,
        Action::BatchOpen { batch_id, item_id } => {
            notify::batch_open(ctx, message_id, batch_id, item_id).await
        }
        Action::BatchMove { batch_id, item_id } => {
            notify::batch_move(ctx, message_id, batch_id, item_id).await
        }
        Action::BatchCompleteAll { batch_id } => {
            notify::batch_complete_all(ctx, message_id, batch_id).await
        }
        Action::BatchSnoozeAll { batch_id } => {
            notify::batch_snooze_all(ctx, message_id, batch_id).await
        }

        Action::DraftEdit { draft_id, index } => capture::edit(ctx, draft_id, index).await,
        Action::DraftAssign {
            draft_id,
            index,
            user_id,
        } => capture::assign(ctx, draft_id, index, user_id).await,
        Action::DraftDue {
            draft_id,
            index,
            choice,
        } => capture::due(ctx, draft_id, index, choice).await,
        Action::DraftEditDue { draft_id, index } => capture::edit_due(ctx, draft_id, index).await,
        Action::DraftList {
            draft_id,
            index,
            list_id,
        } => capture::choose_list(ctx, draft_id, index, list_id).await,
        Action::DraftAllDay { draft_id, index } => capture::all_day(ctx, draft_id, index).await,
        Action::DraftTime { draft_id, index } => {
            forms::start_draft_time(ctx, draft_id, index).await
        }
        Action::DraftRemove { draft_id, index } => capture::remove(ctx, draft_id, index).await,
        Action::DraftSave { draft_id } => capture::save(ctx, draft_id).await,
        Action::DraftCancel { draft_id } => capture::cancel(ctx, draft_id).await,
        Action::DraftUndo { draft_id } => capture::undo(ctx, draft_id).await,

        Action::ShoppingSetMode {
            list_id,
            from_lists,
            mode,
        } => shopping_manage::set_mode(ctx, list_id, from_lists, mode).await,
        Action::ShoppingTextStart { target, back } => {
            forms::start_shopping_text(ctx, target, back).await
        }
        Action::ShoppingCategoryMove {
            category_id,
            up,
            back,
        } => shopping_manage::move_category(ctx, category_id, up, back).await,
        Action::ShoppingCategoryDelete { category_id, back } => {
            shopping_manage::delete_category(ctx, category_id, back).await
        }
        Action::ShoppingStoreDelete { store_id, back } => {
            shopping_manage::delete_store(ctx, store_id, back).await
        }
        Action::ShoppingStoreOrderSelect {
            store_id,
            category_id,
            page,
            back,
        } => shopping_manage::store_order_select(ctx, store_id, category_id, page, back).await,
        Action::ShoppingStoreOrderMove {
            store_id,
            category_id,
            up,
            page,
            back,
        } => shopping_manage::store_order_move(ctx, store_id, category_id, up, page, back).await,
        Action::ItemSetCategory {
            item_id,
            version,
            category_id,
            back,
        } => shopping_manage::item_set_category(ctx, item_id, version, category_id, back).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::rich::button;

    #[test]
    fn keyboard_rows_are_a_single_row_with_the_menu_and_digest_buttons() {
        assert_eq!(
            keyboard_rows(),
            vec![vec![
                ru::MENU_BUTTON.to_owned(),
                ru::DIGEST_KEYBOARD_BUTTON.to_owned(),
            ]]
        );
    }

    #[test]
    fn banner_with_a_button_is_rendered_above_the_screen() {
        let banner = Banner::with_buttons(
            "✅ Выполнено: Оплатить интернет",
            vec![button("↩️ Отменить", Action::Refresh)],
        );
        let mut ui = Ui::new().heading("Задачи · 1");
        banner.prepend_to(&mut ui);

        let html = rich::render(&ui, &["t:0000000000000001".to_owned()]).html;

        assert_eq!(
            html,
            "<p><b>✅ Выполнено: Оплатить интернет</b></p>\n\
             <tg-button-row><tg-button type=\"callback_data\" data=\"t:0000000000000001\">\
             ↩️ Отменить</tg-button></tg-button-row>\n\
             <h3>Задачи · 1</h3>"
        );
    }
}
