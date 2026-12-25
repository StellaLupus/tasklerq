//! Модель бота: экраны, действия кнопок и черновик элемента.
//!
//! Экран и действие сериализуются в JSON. Экран хранится в `telegram_views`
//! (по нему перерисовывается устаревшее сообщение), действие — в
//! `callback_tokens` рядом с токеном кнопки.

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::capture::draft::DueChoice;
use crate::domain::bulk::BulkDuePreset;
use crate::domain::error::DomainError;
use crate::domain::events::end_day;
use crate::domain::first_contact::FirstContact;
use crate::domain::models::{
    Field, Item, ItemPatch, ItemPriority, ItemReminderMode, ItemStatus, ListKind, MonthRule,
    NewItem, Recurrence, RecurrenceFreq, RecurrenceInput, SubtaskInput,
};
use crate::domain::recurrence::resolve_local;
use crate::domain::search::{
    AssigneeFilter, BuiltInPreset, DuePreset, FilterSpec, SavedViewScope, SearchSort, StatusQuery,
};
use crate::domain::settings::ReminderMinPriority;
use crate::domain::shopping::ShoppingSortMode;
use crate::domain::validation::MAX_INPUT_QUANTITY;
use crate::telegram::rich::{Button, View, button};
use crate::telegram::ru;

/// Экран бота с кнопками-действиями.
pub type Ui = View<Action>;

/// Размер страницы списков и результатов.
pub const PAGE_SIZE: usize = 8;

/// Размер страницы списка покупок.
pub const SHOPPING_PAGE_SIZE: usize = 16;

/// Информационный экран первого контакта без формы онбординга.
///
/// `FirstContact::Onboard` сюда не входит: он открывает форму, а не экран.
/// Старое или битое состояние с `onboard` не десериализуется, и `refresh`
/// заменяет его меню.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum FirstContactScreen {
    /// Это частное пространство: попросить приглашение у владельца.
    AskInvite,
    /// Нужно назначить владельца командой CLI с этим Telegram ID.
    AdminCommand(i64),
    /// То же, но учётка администратора уже создана: добавить подсказку
    /// попросить ссылку-claim.
    AdminCommandWithHint(i64),
    /// Инсталляция ещё не настроена, подробностей нет.
    NotConfigured,
    /// В `single` больше одного household: вмешательство администратора.
    NeedsAdmin,
}

impl FirstContactScreen {
    /// Экран для исхода классификатора; `None` — это онбординг.
    ///
    /// [`FirstContact::ClaimOwner`] обрабатывается вызывающим до сборки экрана:
    /// назначение владельца — действие, а не информационный экран. Fail-closed
    /// ответ здесь страхует от случайного вызова с этим исходом.
    pub fn from_contact(contact: FirstContact) -> Option<Self> {
        match contact {
            FirstContact::Onboard => None,
            FirstContact::AskInvite => Some(Self::AskInvite),
            FirstContact::AdminCommand {
                telegram_id,
                admin_exists: false,
            } => Some(Self::AdminCommand(telegram_id)),
            FirstContact::AdminCommand {
                telegram_id,
                admin_exists: true,
            } => Some(Self::AdminCommandWithHint(telegram_id)),
            FirstContact::ClaimOwner(_) => Some(Self::NotConfigured),
            FirstContact::NotConfigured => Some(Self::NotConfigured),
            FirstContact::NeedsAdmin => Some(Self::NeedsAdmin),
        }
    }
}

/// Фильтр статуса в поиске.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusFilter {
    /// Только открытые.
    Open,
    /// Только выполненные.
    Done,
    /// Любые.
    All,
}

impl StatusFilter {
    /// Преобразовать в доменный `StatusQuery`.
    pub const fn to_query(self) -> StatusQuery {
        match self {
            Self::Open => StatusQuery::Open,
            Self::Done => StatusQuery::Done,
            Self::All => StatusQuery::All,
        }
    }

    /// Преобразовать из доменного `StatusQuery`.
    pub const fn from_query(query: StatusQuery) -> Self {
        match query {
            StatusQuery::Open => Self::Open,
            StatusQuery::Done => Self::Done,
            StatusQuery::All => Self::All,
        }
    }
}

/// Собрать эффективный `FilterSpec` из полей `Screen::Results`, сохраняя
/// синхронизацию `query`/`status` и остальных фильтров.
pub fn results_filter(
    query: &str,
    status: StatusFilter,
    filter: Option<&FilterSpec>,
) -> FilterSpec {
    let mut spec = filter.cloned().unwrap_or_default();
    let trimmed = query.trim();
    spec.q = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    spec.status = status.to_query();
    spec
}

/// Экран навигации.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Screen {
    /// Главное меню.
    Menu,
    /// Приветствие после создания пространства.
    Welcome,
    /// Информационный экран первого контакта без формы онбординга.
    FirstContact(FirstContactScreen),
    /// Все списки.
    Lists,
    /// Повестка: события и задачи по дням из календарной развёртки.
    Agenda {
        /// Список событий; без значения — общая повестка.
        list: Option<Uuid>,
        /// Страница-окно по семь дней с нуля.
        page: u32,
    },
    /// Список задач или покупок.
    List {
        /// Список.
        list_id: Uuid,
        /// Страница с нуля.
        page: u32,
        /// Режим правки покупок: тап по строке открывает карточку. Старое
        /// состояние без поля читается как обычный режим.
        #[serde(default)]
        edit: bool,
        /// Список открыт с экрана «Все списки»: «Назад» ведёт туда, а не в
        /// меню. Старое состояние без поля читается как список из меню.
        #[serde(default)]
        from_lists: bool,
    },
    /// Карточка элемента.
    Item {
        /// Элемент.
        item_id: Uuid,
        /// Куда ведёт «Назад».
        back: Box<Screen>,
        /// Выполнение, из записи журнала которого открыта карточка. Старое
        /// состояние без поля читается как карточка без контекста.
        #[serde(default)]
        completion_id: Option<Uuid>,
    },
    /// Быстрый выбор срока в карточке задачи.
    Due {
        /// Элемент.
        item_id: Uuid,
        /// Экран за карточкой: туда ведёт «Назад» и туда же возвращает
        /// сохранение срока.
        back: Box<Screen>,
    },
    /// Единый редактор элемента или открытый экран его поля.
    Editor {
        /// Элемент; у создания его ещё нет.
        item_id: Option<Uuid>,
        /// Куда ведёт «✖ Отмена» и куда возвращает сохранение.
        back: Box<Screen>,
    },
    /// Результат удаления с кнопкой отмены.
    Deleted {
        /// Элемент.
        item_id: Uuid,
        /// Название на момент удаления.
        title: String,
        /// Куда ведёт «Назад».
        back: Box<Screen>,
    },
    /// Подтверждение удаления.
    ConfirmDelete {
        /// Элемент.
        item_id: Uuid,
        /// Куда вернуться.
        back: Box<Screen>,
    },
    /// Подтверждение очистки выполненных покупок.
    ConfirmClear {
        /// Список.
        list_id: Uuid,
        /// Список открыт с экрана «Все списки». Старое состояние без поля
        /// читается как список из меню.
        #[serde(default)]
        from_lists: bool,
    },
    /// Результат очистки с кнопкой отмены.
    Cleared {
        /// Список.
        list_id: Uuid,
        /// Удалённые позиции.
        item_ids: Vec<Uuid>,
        /// Список открыт с экрана «Все списки». Старое состояние без поля
        /// читается как список из меню.
        #[serde(default)]
        from_lists: bool,
    },
    /// Подтверждение удаления участника.
    ConfirmRemove {
        /// Участник.
        user_id: Uuid,
    },
    /// Подтверждение передачи владения.
    ConfirmTransfer {
        /// Новый владелец.
        user_id: Uuid,
    },
    /// Подтверждение отзыва API-токена.
    ConfirmRevokeToken {
        /// Токен.
        token_id: Uuid,
    },
    /// Подтверждение выхода.
    ConfirmLeave,
    /// Ссылка на только что созданное приглашение.
    InviteCreated {
        /// Приглашение.
        invite_id: Uuid,
        /// Открытый код; в `telegram_views` не должен храниться дольше экрана.
        code: String,
    },
    /// Мои задачи.
    Mine {
        /// Страница.
        page: u32,
    },
    /// Журнал выполнений household, открытый из списка задач.
    History {
        /// Страница с нуля.
        page: u32,
        /// Список задач, из которого открыт журнал: туда ведёт «Назад».
        back: Box<Screen>,
    },
    /// Результаты поиска.
    Results {
        /// Запрос.
        query: String,
        /// Фильтр статуса.
        status: StatusFilter,
        /// Страница.
        page: u32,
        /// Расширенная спецификация фильтров (обратная совместимость и откат на v0.3.2).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filter: Option<Box<FilterSpec>>,
    },
    /// Экран «📌 Виды»: встроенные пресеты и пользовательские виды.
    Views {
        /// Страница пользовательских видов с нуля.
        #[serde(default)]
        page: u32,
    },
    /// Выдача встроенного пресета видов.
    BuiltInView {
        /// Встроенный пресет.
        preset: BuiltInPreset,
        /// Страница с нуля.
        #[serde(default)]
        page: u32,
    },
    /// Выдача сохранённого вида.
    SavedView {
        /// Идентификатор сохранённого вида.
        view_id: Uuid,
        /// Страница с нуля.
        #[serde(default)]
        page: u32,
    },
    /// Подтверждение удаления сохранённого вида.
    ConfirmDeleteView {
        /// Идентификатор сохранённого вида.
        view_id: Uuid,
    },
    /// Настройки.
    Settings,
    /// Профиль пользователя: имя и часовой пояс.
    Profile,
    /// Опасные действия: удаление пространства или выход.
    Danger,
    /// Настройки уведомлений.
    Notifications,
    /// Настройки напоминаний о сроках (глубина 4).
    ReminderSettings,
    /// Выбор смещений напоминаний для задач или событий (глубина 5).
    ReminderOffsets {
        /// Цель: задачи или события.
        target: ReminderOffsetTarget,
    },
    /// Настройки повторов просроченных задач (глубина 5).
    OverdueSettings,
    /// Настройки утренней и вечерней сводок (глубина 4).
    DigestSettings,
    /// Выбор сохранённого вида для сводки (глубина 5).
    DigestViewPicker {
        /// Страница с нуля.
        #[serde(default)]
        page: usize,
    },
    /// Настройки тихих часов (глубина 4).
    QuietSettings,
    /// Выбор за сколько напоминать о сроке (алиас для открытых сессий).
    LeadTime,
    /// Выбор часового пояса.
    Timezones,
    /// Участники household.
    Family,
    /// Активные API-токены household.
    Integrations {
        /// Страница с нуля.
        page: u32,
    },
    /// Карточка участника.
    Member {
        /// Участник.
        user_id: Uuid,
    },
    /// Активные приглашения.
    Invites,
    /// Журнал членства.
    Journal {
        /// Страница.
        page: u32,
    },
    /// Выбор режима сортировки списка покупок.
    ShoppingMode {
        /// Список покупок.
        list_id: Uuid,
        /// Список открыт с экрана «Все списки».
        #[serde(default)]
        from_lists: bool,
    },
    /// Управление отделами и магазинами покупок.
    ShoppingManage {
        /// Куда ведёт «Назад».
        back: Box<Screen>,
    },
    /// Список отделов покупок household.
    ShoppingCategories {
        /// Страница с нуля.
        #[serde(default)]
        page: u32,
        /// Куда ведёт «Назад».
        back: Box<Screen>,
    },
    /// Карточка отдела покупок.
    ShoppingCategory {
        /// Идентификатор отдела.
        category_id: Uuid,
        /// Куда ведёт «Назад».
        back: Box<Screen>,
    },
    /// Подтверждение удаления отдела покупок.
    ConfirmDeleteCategory {
        /// Идентификатор отдела.
        category_id: Uuid,
        /// Куда ведёт «Назад».
        back: Box<Screen>,
    },
    /// Список магазинов household.
    ShoppingStores {
        /// Страница с нуля.
        #[serde(default)]
        page: u32,
        /// Куда ведёт «Назад».
        back: Box<Screen>,
    },
    /// Карточка магазина.
    ShoppingStore {
        /// Идентификатор магазина.
        store_id: Uuid,
        /// Куда ведёт «Назад».
        back: Box<Screen>,
    },
    /// Настройка порядка отделов магазина.
    ShoppingStoreOrder {
        /// Идентификатор магазина.
        store_id: Uuid,
        /// Выбранный отдел для сдвига.
        #[serde(default)]
        selected_category_id: Option<Uuid>,
        /// Страница с нуля.
        #[serde(default)]
        page: u32,
        /// Куда ведёт «Назад».
        back: Box<Screen>,
    },
    /// Подтверждение удаления магазина.
    ConfirmDeleteStore {
        /// Идентификатор магазина.
        store_id: Uuid,
        /// Куда ведёт «Назад».
        back: Box<Screen>,
    },
    /// Быстрый выбор отдела покупки с карточки.
    ItemCategory {
        /// Идентификатор элемента.
        item_id: Uuid,
        /// Страница с нуля.
        #[serde(default)]
        page: u32,
        /// Куда ведёт «Назад».
        back: Box<Screen>,
    },
    /// Текущий шаг формы из `conversation_states`.
    Form,
    /// Текст принят и ждёт разбора в фоне.
    Processing {
        /// Задание разбора; у старого состояния до выкатки его нет.
        #[serde(default)]
        job_id: Option<Uuid>,
    },
    /// Черновик capture: карточка, результат или причина, по которой он закрыт.
    Draft {
        /// Черновик.
        draft_id: Uuid,
    },
}

impl Screen {
    /// Экран, который запоминается для перерисовки. Одноразовые данные
    /// (например, код приглашения) в базе не сохраняются.
    pub fn persisted(&self) -> Self {
        match self {
            Self::InviteCreated { .. } => Self::Invites,
            other => other.clone(),
        }
    }

    /// Глубина экрана от главного меню: меню — 1, его прямые разделы — 2.
    pub fn depth(&self) -> usize {
        match self {
            Self::Menu | Self::Welcome | Self::FirstContact(_) => 1,
            Self::Lists
            | Self::Agenda { .. }
            | Self::Mine { .. }
            | Self::Results { .. }
            | Self::Views { .. }
            | Self::Settings
            | Self::Form
            | Self::Processing { .. }
            | Self::Draft { .. } => 2,
            Self::BuiltInView { .. } | Self::SavedView { .. } => 3,
            Self::ConfirmDeleteView { .. } => 4,
            Self::List {
                from_lists: true, ..
            } => 3,
            Self::List { .. } => 2,
            Self::Item { back, .. }
            | Self::History { back, .. }
            | Self::Deleted { back, .. }
            | Self::ConfirmDelete { back, .. } => back.depth() + 1,
            Self::Editor { back, .. } => back.depth() + 1,
            Self::Due { back, .. } => back.depth() + 2,
            Self::ConfirmClear {
                from_lists: true, ..
            }
            | Self::Cleared {
                from_lists: true, ..
            }
            | Self::ShoppingMode {
                from_lists: true, ..
            } => 4,
            Self::ConfirmClear { .. } | Self::Cleared { .. } | Self::ShoppingMode { .. } => 3,
            Self::ShoppingManage { back }
            | Self::ShoppingCategories { back, .. }
            | Self::ShoppingCategory { back, .. }
            | Self::ConfirmDeleteCategory { back, .. }
            | Self::ShoppingStores { back, .. }
            | Self::ShoppingStore { back, .. }
            | Self::ShoppingStoreOrder { back, .. }
            | Self::ConfirmDeleteStore { back, .. }
            | Self::ItemCategory { back, .. } => back.depth() + 1,
            Self::Profile
            | Self::Danger
            | Self::Notifications
            | Self::Family
            | Self::Integrations { .. }
            | Self::Journal { .. } => 3,
            Self::LeadTime
            | Self::ReminderSettings
            | Self::DigestSettings
            | Self::QuietSettings
            | Self::Timezones
            | Self::ConfirmLeave => 4,
            Self::Member { .. } | Self::Invites | Self::ConfirmRevokeToken { .. } => 4,
            Self::ReminderOffsets { .. }
            | Self::OverdueSettings
            | Self::DigestViewPicker { .. }
            | Self::ConfirmRemove { .. }
            | Self::ConfirmTransfer { .. }
            | Self::InviteCreated { .. } => 5,
        }
    }

    /// Короткое имя экрана для хлебных крошек.
    fn crumb(&self) -> &'static str {
        match self {
            Self::Menu => "Меню",
            Self::Welcome => "Пространство создано",
            Self::FirstContact(_) => "Первый контакт",
            Self::Lists => "Все списки",
            Self::Agenda { .. } => "Повестка",
            Self::List { .. } => "Список",
            Self::Item { .. } => "Карточка",
            Self::Due { .. } => "Срок",
            Self::Editor { .. } => "Редактор",
            Self::Deleted { .. } => "Удалено",
            Self::ConfirmDelete { .. } => "Удаление",
            Self::ConfirmClear { .. } => "Очистка",
            Self::Cleared { .. } => "Очищено",
            Self::ConfirmRemove { .. } => "Удаление участника",
            Self::ConfirmTransfer { .. } => "Передача владения",
            Self::ConfirmRevokeToken { .. } => "Отзыв токена",
            Self::ConfirmLeave => "Выход",
            Self::InviteCreated { .. } => "Приглашение создано",
            Self::Mine { .. } => "Мои задачи",
            Self::History { .. } => "История",
            Self::Results { .. } => "Поиск",
            Self::Views { .. } => "Виды",
            Self::BuiltInView { preset, .. } => match preset {
                BuiltInPreset::Overdue => "Просроченные",
                BuiltInPreset::UrgentHigh => "Срочные и важные",
                BuiltInPreset::Unassigned => "Общие",
                BuiltInPreset::NoDue => "Без срока",
            },
            Self::SavedView { .. } => "Вид",
            Self::ConfirmDeleteView { .. } => "Удаление",
            Self::Settings => "Настройки",
            Self::Profile => "Профиль",
            Self::Danger => "Опасное",
            Self::Notifications => "Уведомления",
            Self::ReminderSettings => "Напоминания",
            Self::ReminderOffsets {
                target: ReminderOffsetTarget::Tasks,
            } => "Смещения задач",
            Self::ReminderOffsets {
                target: ReminderOffsetTarget::Events,
            } => "Смещения событий",
            Self::OverdueSettings => "Просроченные",
            Self::DigestSettings => "Сводки",
            Self::DigestViewPicker { .. } => "Вид сводки",
            Self::QuietSettings => "Тихие часы",
            Self::LeadTime => "Время напоминания",
            Self::Timezones => "Часовой пояс",
            Self::Family => "Семья",
            Self::Integrations { .. } => "Интеграции",
            Self::Member { .. } => "Участник",
            Self::Invites => "Приглашения",
            Self::Journal { .. } => "Журнал",
            Self::ShoppingMode { .. } => "Сортировка",
            Self::ShoppingManage { .. } => "Магазины и отделы",
            Self::ShoppingCategories { .. } => "Отделы",
            Self::ShoppingCategory { .. } => "Отдел",
            Self::ConfirmDeleteCategory { .. } => "Удаление",
            Self::ShoppingStores { .. } => "Магазины",
            Self::ShoppingStore { .. } => "Магазин",
            Self::ShoppingStoreOrder { .. } => "Порядок отделов",
            Self::ConfirmDeleteStore { .. } => "Удаление",
            Self::ItemCategory { .. } => "Отдел",
            Self::Form => "Форма",
            Self::Processing { .. } => "Разбираю сообщение…",
            Self::Draft { .. } => "Черновик",
        }
    }

    /// Короткие имена родителей от меню, без текущего экрана.
    fn parents(&self) -> Vec<&'static str> {
        match self {
            Self::Menu | Self::Welcome | Self::FirstContact(_) => Vec::new(),
            Self::Lists
            | Self::Agenda { .. }
            | Self::Mine { .. }
            | Self::Results { .. }
            | Self::Views { .. }
            | Self::Settings
            | Self::Form
            | Self::Processing { .. }
            | Self::Draft { .. } => Vec::new(),
            Self::BuiltInView { .. } | Self::SavedView { .. } => vec!["Виды"],
            Self::ConfirmDeleteView { .. } => vec!["Виды", "Вид"],
            Self::List {
                from_lists: true, ..
            } => vec!["Все списки"],
            Self::List { .. } => Vec::new(),
            Self::Item { back, .. }
            | Self::History { back, .. }
            | Self::Deleted { back, .. }
            | Self::ConfirmDelete { back, .. } => {
                let mut parents = back.parents();
                parents.push(back.crumb());
                parents
            }
            Self::Editor { back, .. } => {
                let mut parents = back.parents();
                parents.push(back.crumb());
                parents
            }
            Self::Due { back, .. } => {
                let mut parents = back.parents();
                parents.push(back.crumb());
                parents.push("Карточка");
                parents
            }
            Self::ConfirmClear {
                from_lists: true, ..
            }
            | Self::Cleared {
                from_lists: true, ..
            }
            | Self::ShoppingMode {
                from_lists: true, ..
            } => vec!["Все списки", "Список"],
            Self::ConfirmClear { .. } | Self::Cleared { .. } | Self::ShoppingMode { .. } => {
                vec!["Список"]
            }
            Self::ShoppingManage { back }
            | Self::ShoppingCategories { back, .. }
            | Self::ShoppingCategory { back, .. }
            | Self::ConfirmDeleteCategory { back, .. }
            | Self::ShoppingStores { back, .. }
            | Self::ShoppingStore { back, .. }
            | Self::ShoppingStoreOrder { back, .. }
            | Self::ConfirmDeleteStore { back, .. }
            | Self::ItemCategory { back, .. } => {
                let mut parents = back.parents();
                parents.push(back.crumb());
                parents
            }
            Self::Notifications
            | Self::Family
            | Self::Integrations { .. }
            | Self::Journal { .. }
            | Self::Profile
            | Self::Danger => vec!["Настройки"],
            Self::LeadTime
            | Self::ReminderSettings
            | Self::DigestSettings
            | Self::QuietSettings => vec!["Настройки", "Уведомления"],
            Self::ReminderOffsets { .. } | Self::OverdueSettings => {
                vec!["Настройки", "Уведомления", "Напоминания"]
            }
            Self::DigestViewPicker { .. } => vec!["Настройки", "Уведомления", "Сводки"],
            Self::Timezones => vec!["Настройки", "Профиль"],
            Self::ConfirmLeave => vec!["Настройки", "Опасное"],
            Self::Member { .. } | Self::Invites => vec!["Настройки", "Семья"],
            Self::ConfirmRemove { .. } | Self::ConfirmTransfer { .. } => {
                vec!["Настройки", "Семья", "Участник"]
            }
            Self::ConfirmRevokeToken { .. } => vec!["Настройки", "Интеграции"],
            Self::InviteCreated { .. } => vec!["Настройки", "Семья", "Приглашения"],
        }
    }

    /// Хлебные крошки экрана: имена родителей и `title` через « › », не
    /// длиннее 60 символов. `parent` подменяет имя списка-родителя, если оно
    /// зависит от данных.
    pub fn trail(&self, title: &str, parent: Option<&str>) -> String {
        self.trail_with_names(title, parent, None, None)
    }

    /// Крошки по фактической цепочке `back` с настоящими именами: вместо
    /// служебного «Список» или «Вид» подставляется имя родителя, вместо
    /// «Карточка» — название элемента, а `extra` добавляет служебный экран
    /// между последним родителем и заголовком (например, «Редактор»).
    pub fn trail_with_names(
        &self,
        title: &str,
        parent_name: Option<&str>,
        card_title: Option<&str>,
        extra: Option<&str>,
    ) -> String {
        let deep = self.depth() > 2;
        let mut parts: Vec<String> = if deep {
            self.parents().into_iter().map(str::to_owned).collect()
        } else {
            Vec::new()
        };
        for part in &mut parts {
            let replacement = match part.as_str() {
                "Список" | "Вид" => parent_name,
                "Карточка" => card_title,
                _ => None,
            };
            if let Some(replacement) = replacement {
                *part = replacement.to_owned();
            }
        }
        if deep && let Some(extra) = extra {
            parts.push(extra.to_owned());
        }
        parts.push(title.to_owned());
        clip_trail(parts.join(" › "))
    }
}

/// Заголовок экрана с хлебными крошками. Если крошки обрезали `title`, полный
/// текст показывается отдельным абзацем: получатель и действие должны
/// оставаться видимыми.
pub fn screen_heading(screen: &Screen, title: &str, parent: Option<&str>) -> Ui {
    screen_heading_names(screen, title, parent, None, None)
}

/// Заголовок экрана с крошками по цепочке `back` и настоящими именами
/// списка и карточки.
pub fn screen_heading_names(
    screen: &Screen,
    title: &str,
    list_name: Option<&str>,
    card_title: Option<&str>,
    extra: Option<&str>,
) -> Ui {
    let trail = screen.trail_with_names(title, list_name, card_title, extra);
    let mut ui = Ui::new().heading(trail.clone());
    if !trail.contains(title) {
        ui = ui.text(title.to_owned());
    }
    ui
}

/// Обрезать хлебные крошки до 60 символов.
fn clip_trail(text: String) -> String {
    const MAX: usize = 60;
    if text.chars().count() <= MAX {
        return text;
    }
    let mut clipped: String = text.chars().take(MAX.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

/// Шаг формы элемента.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// Выбор списка.
    List,
    /// Название.
    Title,
    /// Срок.
    Due,
    /// Ввод даты текстом.
    DueText,
    /// Конец события.
    End,
    /// Ввод конца события текстом.
    EndText,
    /// Приоритет.
    Priority,
    /// Исполнитель.
    Assignee,
    /// Теги.
    Tags,
    /// Ввод нового тега.
    NewTag,
    /// Подзадачи.
    Subtasks,
    /// Повторение.
    Recurrence,
    /// Дни недели повторения.
    Weekdays,
    /// Правило месяца.
    MonthRule,
    /// Интервал повторения.
    Interval,
    /// Количество.
    Quantity,
    /// Единица измерения.
    Unit,
    /// Отдел покупки.
    Category,
    /// Напоминания элемента.
    Reminder,
    /// Ввод точного времени напоминания текстом.
    RemindAtText,
    /// Заметка.
    Notes,
}

impl Step {
    /// Шаг ждёт текст от пользователя.
    pub const fn expects_text(self) -> bool {
        matches!(
            self,
            Self::Title
                | Self::DueText
                | Self::EndText
                | Self::NewTag
                | Self::Subtasks
                | Self::Interval
                | Self::Quantity
                | Self::Unit
                | Self::RemindAtText
                | Self::Notes
        )
    }
}

/// Поле редактора, которое пользователь уже менял.
///
/// Связанные экраны одного поля (`Due` и `DueText`, `Recurrence`, `Weekdays`,
/// `MonthRule` и `Interval`) дают одно и то же значение, поэтому в `touched`
/// попадает именно поле, а не открытый экран.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditorField {
    /// Название.
    Title,
    /// Срок.
    Due,
    /// Конец события.
    End,
    /// Приоритет.
    Priority,
    /// Исполнитель.
    Assignee,
    /// Теги.
    Tags,
    /// Подзадачи.
    Subtasks,
    /// Повторение.
    Recurrence,
    /// Описание или заметка.
    Notes,
    /// Список.
    List,
    /// Количество.
    Quantity,
    /// Единица измерения.
    Unit,
    /// Отдел покупки.
    Category,
    /// Напоминания элемента.
    Reminder,
}

impl EditorField {
    /// Поле, к которому относится открытый экран шага.
    pub const fn from_step(step: Step) -> Option<Self> {
        match step {
            Step::Title => Some(Self::Title),
            Step::Due | Step::DueText => Some(Self::Due),
            Step::End | Step::EndText => Some(Self::End),
            Step::Priority => Some(Self::Priority),
            Step::Assignee => Some(Self::Assignee),
            Step::Tags | Step::NewTag => Some(Self::Tags),
            Step::Subtasks => Some(Self::Subtasks),
            Step::Recurrence | Step::Weekdays | Step::MonthRule | Step::Interval => {
                Some(Self::Recurrence)
            }
            Step::Notes => Some(Self::Notes),
            Step::List => Some(Self::List),
            Step::Quantity => Some(Self::Quantity),
            Step::Unit => Some(Self::Unit),
            Step::Category => Some(Self::Category),
            Step::Reminder | Step::RemindAtText => Some(Self::Reminder),
        }
    }

    /// Шаг, который строит патч только для этого поля.
    pub const fn step(self) -> Step {
        match self {
            Self::Title => Step::Title,
            Self::Due => Step::Due,
            Self::End => Step::End,
            Self::Priority => Step::Priority,
            Self::Assignee => Step::Assignee,
            Self::Tags => Step::Tags,
            Self::Subtasks => Step::Subtasks,
            Self::Recurrence => Step::Recurrence,
            Self::Notes => Step::Notes,
            Self::List => Step::List,
            Self::Quantity => Step::Quantity,
            Self::Unit => Step::Unit,
            Self::Category => Step::Category,
            Self::Reminder => Step::Reminder,
        }
    }
}

/// Снимок значений элемента при открытии редактора.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemSnapshot {
    /// Список.
    pub list_id: Uuid,
    /// Название.
    pub title: String,
    /// Описание.
    pub notes: Option<String>,
    /// Срок со временем.
    pub due_at: Option<DateTime<Utc>>,
    /// Вседневный срок.
    pub due_date: Option<NaiveDate>,
    /// Конец события со временем.
    #[serde(default)]
    pub end_at: Option<DateTime<Utc>>,
    /// Вседневный конец события (включительно).
    #[serde(default)]
    pub end_date: Option<NaiveDate>,
    /// Приоритет.
    pub priority: ItemPriority,
    /// Исполнитель.
    pub assignee: Option<Uuid>,
    /// Теги.
    pub tags: Vec<String>,
    /// Подзадачи.
    pub subtasks: Vec<SubtaskDraft>,
    /// Правило повторения.
    pub recurrence: Option<Recurrence>,
    /// Количество.
    pub quantity: Option<f64>,
    /// Единица измерения.
    pub unit: Option<String>,
    /// Отдел покупки.
    #[serde(default)]
    pub category_id: Option<Uuid>,
    /// Режим индивидуальных напоминаний.
    #[serde(default)]
    pub reminder_mode: ItemReminderMode,
    /// Пользовательские смещения напоминаний (минуты).
    #[serde(default)]
    pub reminder_offsets: Option<Vec<u16>>,
    /// Точное время разового напоминания.
    #[serde(default)]
    pub remind_at: Option<DateTime<Utc>>,
}

impl ItemSnapshot {
    /// Снять значения с сохранённого элемента.
    pub fn from_item(item: &Item) -> Self {
        Self {
            list_id: item.list_id,
            title: item.title.clone(),
            notes: item.notes.clone(),
            due_at: item.due_at,
            due_date: item.due_date,
            end_at: item.end_at,
            end_date: item.end_date,
            priority: item.priority,
            assignee: item.assignee_user_id,
            tags: item.tags.iter().map(|tag| tag.name.clone()).collect(),
            subtasks: item
                .subtasks
                .iter()
                .map(|subtask| SubtaskDraft {
                    title: subtask.title.clone(),
                    done: subtask.status == ItemStatus::Done,
                })
                .collect(),
            recurrence: item.recurrence.clone(),
            quantity: item.quantity,
            unit: item.unit.clone(),
            category_id: item.category_id,
            reminder_mode: item.reminder_mode,
            reminder_offsets: item.reminder_offsets.clone(),
            remind_at: item.remind_at,
        }
    }
}

/// Что правит единый редактор.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum EditorTarget {
    /// Новый элемент: поля ещё не записаны.
    New {
        /// Вид списка на момент открытия.
        kind: ListKind,
        /// Куда вернуться после сохранения или отмены.
        back: Screen,
    },
    /// Существующий элемент.
    Item {
        /// Элемент.
        item_id: Uuid,
        /// Значения полей при открытии редактора.
        base: Box<ItemSnapshot>,
        /// Куда вернуться после сохранения или отмены.
        back: Screen,
    },
    /// Пункт черновика LLM: правится в черновике, а не в элементе.
    DraftItem {
        /// Черновик.
        draft_id: Uuid,
        /// Номер элемента с нуля.
        index: usize,
        /// Вид списка пункта на момент открытия.
        kind: ListKind,
        /// У пункта не было выбранного списка: перед сохранением его нужно
        /// выбрать.
        #[serde(default)]
        list_missing: bool,
    },
}

/// Выбор на кнопке внутри формы.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "c", content = "v", rename_all = "snake_case")]
pub enum Choice {
    /// Выбрать список для нового элемента.
    List(Uuid),
    /// Срок «сегодня».
    DueToday,
    /// Срок «завтра».
    DueTomorrow,
    /// Без срока.
    DueNone,
    /// Без конца события.
    EndNone,
    /// Приоритет.
    Priority(ItemPriority),
    /// Исполнитель; `None` снимает.
    Assignee(Option<Uuid>),
    /// Включить или выключить тег.
    TagToggle(String),
    /// Отметить подзадачу.
    SubtaskToggle(usize),
    /// Удалить подзадачу.
    SubtaskRemove(usize),
    /// Частота повторения; `None` отключает.
    Freq(Option<RecurrenceFreq>),
    /// День недели повторения.
    Weekday(i16),
    /// Правило месяца.
    MonthRule(MonthRule),
    /// Интервал.
    Interval(i16),
    /// Количество.
    Quantity(f64),
    /// Единица измерения.
    Unit(String),
    /// Отдел покупки (`None` — «Без категории»).
    Category(Option<Uuid>),
    /// Режим напоминаний элемента (`default` / `mute` / `custom`).
    ReminderMode(ItemReminderMode),
    /// Переключить пресет смещения напоминаний элемента (минуты).
    ReminderOffsetToggle(u16),
    /// Убрать точное время напоминания (`remind_at = None`).
    RemindAtClear,
}

/// Управление формой.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "f", content = "v", rename_all = "snake_case")]
pub enum FormAct {
    /// Выбор значения.
    Choose(Choice),
    /// Перейти к шагу.
    Go(Step),
    /// Перелистнуть страницу отделов на шаге `Step::Category`.
    CategoryPage(u32),
    /// Закончить многошаговый выбор (теги, подзадачи, дни).
    Done,
    /// Вернуться в редактор с экрана поля без изменения поля.
    Back,
    /// Разрешить конфликт сохранения: «Оставить мой» или «Оставить текущий».
    Conflict {
        /// Оставить значения из редактора.
        mine: bool,
    },
    /// Сохранить.
    Save,
    /// Сохранить, даже если такая позиция уже есть.
    SaveAnyway,
    /// Увеличить количество существующей позиции.
    Increase {
        /// Существующая позиция.
        item_id: Uuid,
        /// Новое количество.
        quantity: f64,
        /// Версия существующей позиции.
        version: i32,
    },
    /// Отменить форму.
    Cancel,
}

/// Шаг конструктора фильтров и сохранённых видов.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterStep {
    /// Хаб конструктора со сводкой выбранных фильтров.
    Hub,
    /// Ввод текстового запроса `q`.
    Query,
    /// Выбор статуса.
    Status,
    /// Выбор типа списка.
    ListKind,
    /// Выбор конкретного списка.
    List,
    /// Выбор исполнителя.
    Assignee,
    /// Мультивыбор приоритетов.
    Priority,
    /// Мультивыбор тегов.
    Tags,
    /// Выбор относительного пресета срока.
    Due,
    /// Выбор сортировки.
    Sort,
    /// Выбор области видимости при сохранении вида.
    SaveScope,
    /// Ввод названия сохранённого вида.
    SaveName,
}

impl FilterStep {
    /// Шаг ждёт ввод текста от пользователя.
    pub const fn expects_text(self) -> bool {
        matches!(self, Self::Query | Self::SaveName)
    }
}

/// Состояние конструктора фильтров и сохранённых видов.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilterBuilder {
    /// Собираемая спецификация фильтра.
    pub spec: FilterSpec,
    /// Текущий шаг конструктора.
    pub step: FilterStep,
    /// Экран возврата при отмене.
    pub back: Screen,
    /// Идентификатор редактируемого сохранённого вида (`None` для нового).
    pub editing_view_id: Option<Uuid>,
    /// Область видимости для сохранения нового вида.
    pub save_scope: Option<SavedViewScope>,
    /// Страница списка тегов.
    #[serde(default)]
    pub tags_page: u32,
    /// Страница выбора списка.
    #[serde(default)]
    pub lists_page: u32,
    /// Последняя ошибка ввода или сохранения.
    #[serde(default)]
    pub error: Option<String>,
    /// Фильтр был изменён в конструкторе (отличает правку фильтра от
    /// переименования существующего вида без перезаписи `filter_json`).
    #[serde(default)]
    pub filter_dirty: bool,
}

/// Действие кнопки внутри конструктора фильтров.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "fa", content = "v", rename_all = "snake_case")]
pub enum FilterAct {
    /// Перейти на шаг конструктора.
    Go(FilterStep),
    /// Задать статус.
    SetStatus(StatusQuery),
    /// Задать тип списка.
    SetListKind(Option<ListKind>),
    /// Задать конкретный список.
    SetList(Option<Uuid>),
    /// Задать фильтр по исполнителю.
    SetAssignee(AssigneeFilter),
    /// Переключить приоритет.
    TogglePriority(ItemPriority),
    /// Переключить тег.
    ToggleTag(String),
    /// Перелистнуть страницу тегов.
    TagsPage(u32),
    /// Перелистнуть страницу списков.
    ListsPage(u32),
    /// Задать пресет срока.
    SetDue(Option<DuePreset>),
    /// Задать сортировку.
    SetSort(SearchSort),
    /// Очистить текстовый запрос `q`.
    ClearQuery,
    /// Сбросить все фильтры.
    Reset,
    /// Применить фильтр и перейти к выдаче.
    Apply,
    /// Перейти к сохранению вида.
    StartSave,
    /// Выбрать область видимости вида.
    SetSaveScope(SavedViewScope),
    /// Вернуться в хаб конструктора.
    Back,
    /// Отменить конструктор.
    Cancel,
}

/// Источник выборки для режима массового выбора.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "bs", content = "v", rename_all = "snake_case")]
pub enum BulkSource {
    /// Встроенный пресет видов.
    BuiltIn(BuiltInPreset),
    /// Сохранённый вид.
    SavedView(Uuid),
    /// Произвольная спецификация фильтра.
    Filter(Box<FilterSpec>),
    /// Список задач.
    TaskList(Uuid),
    /// Экран «Мои задачи».
    Mine,
}

/// Шаг режима массового выбора.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkStep {
    /// Выбор элементов на страницах.
    Selecting,
    /// Выбор пресета срока.
    PickDue,
    /// Выбор целевого списка.
    PickList,
    /// Выбор исполнителя.
    PickAssignee,
    /// Подтверждение удаления.
    ConfirmDelete,
}

/// Состояние режима массового выбора и действий.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkSelect {
    /// Источник выборки.
    pub source: BulkSource,
    /// Текущая страница с нуля.
    #[serde(default)]
    pub page: u32,
    /// Выбранные идентификаторы элементов.
    #[serde(default)]
    pub selected: Vec<Uuid>,
    /// Текущий шаг режима выбора.
    pub step: BulkStep,
    /// Экран возврата после применения или отмены.
    pub back: Screen,
}

/// Действие кнопки внутри режима массового выбора.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "ba", rename_all = "snake_case")]
pub enum BulkAct {
    /// Переключить выбор одного элемента.
    Toggle {
        /// Идентификатор элемента.
        item_id: Uuid,
    },
    /// Перелистнуть страницу.
    Page {
        /// Номер страницы с нуля.
        page: u32,
    },
    /// Выбрать или снять выделение со всех элементов текущей страницы.
    SelectPage,
    /// Выбрать все элементы выборки.
    SelectAll,
    /// Сбросить выбор.
    Clear,
    /// Перейти на шаг режима выбора.
    Step {
        /// Целевой шаг.
        step: BulkStep,
    },
    /// Применить перенос срока по пресету.
    Due {
        /// Пресет срока.
        preset: BulkDuePreset,
    },
    /// Переместить выбранные элементы в другой список.
    MoveList {
        /// Целевой список.
        list_id: Uuid,
    },
    /// Назначить или снять исполнителя.
    Assign {
        /// Новый исполнитель (`None` — сделать общей).
        assignee_user_id: Option<Uuid>,
    },
    /// Завершить выбранные элементы.
    Complete,
    /// Подтвердить удаление выбранных элементов.
    DeleteConfirm,
    /// Выйти из режима массового выбора.
    Cancel,
}

/// Быстрый срок на экране карточки.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuickDue {
    /// Сегодняшняя дата.
    Today,
    /// Завтрашняя дата.
    Tomorrow,
    /// Дата текущего срока не раньше сегодня плюс неделя.
    WeekLater,
    /// Снять срок.
    None,
}

/// Действие кнопки.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "a", rename_all = "snake_case")]
pub enum Action {
    /// Перейти на экран.
    Go {
        /// Экран.
        to: Screen,
    },
    /// Завершить элемент.
    Complete {
        /// Элемент.
        item_id: Uuid,
        /// Версия, которую видел пользователь.
        version: i32,
        /// Куда вернуться.
        back: Screen,
    },
    /// Вернуть элемент в работу.
    Reopen {
        /// Элемент.
        item_id: Uuid,
        /// Версия.
        version: i32,
        /// Куда вернуться.
        back: Screen,
        /// Выполнение, которое возвращается. Без значения возвращается
        /// последнее выполнение элемента, а если его нет — прежний `reopen`.
        #[serde(default)]
        completion_id: Option<Uuid>,
    },
    /// Отменить последнее действие над элементом.
    Undo {
        /// Элемент.
        item_id: Uuid,
        /// Куда вернуться.
        back: Screen,
    },
    /// Запросить подтверждение удаления.
    DeleteAsk {
        /// Элемент.
        item_id: Uuid,
        /// Куда вернуться.
        back: Screen,
    },
    /// Удалить элемент.
    DeleteDo {
        /// Элемент.
        item_id: Uuid,
        /// Куда вернуться.
        back: Screen,
    },
    /// Отменить удаление элемента.
    DeleteUndo {
        /// Элемент.
        item_id: Uuid,
        /// Куда вернуться.
        back: Screen,
    },
    /// Начать создание элемента через редактор.
    Add {
        /// Список; без значения бот возьмёт список по умолчанию.
        list_id: Option<Uuid>,
        /// Вид списка для выбора.
        kind: ListKind,
        /// Экран, откуда начали создание.
        #[serde(default)]
        back: Option<Screen>,
    },
    /// Открыть единый редактор существующего элемента.
    Edit {
        /// Элемент.
        item_id: Uuid,
        /// Куда вернуться после сохранения или отмены.
        back: Screen,
    },
    /// Выбрать быстрый срок в карточке.
    DueSet {
        /// Элемент.
        item_id: Uuid,
        /// Версия, которую видел пользователь.
        version: i32,
        /// Выбранный срок.
        due: QuickDue,
        /// Экран за карточкой.
        back: Screen,
    },
    /// Ввести дату и время текстом из быстрого срока.
    DueText {
        /// Элемент.
        item_id: Uuid,
        /// Версия, которую видел пользователь.
        version: i32,
        /// Экран за карточкой.
        back: Screen,
    },
    /// Действие внутри формы элемента.
    Form {
        /// Что сделать.
        act: FormAct,
    },
    /// Запросить очистку выполненных.
    ClearAsk {
        /// Список.
        list_id: Uuid,
        /// Список открыт с экрана «Все списки». Старый токен без поля
        /// читается как список из меню.
        #[serde(default)]
        from_lists: bool,
    },
    /// Очистить выполненные.
    ClearDo {
        /// Список.
        list_id: Uuid,
        /// Список открыт с экрана «Все списки». Старый токен без поля
        /// читается как список из меню.
        #[serde(default)]
        from_lists: bool,
    },
    /// Отменить очистку выполненных.
    ClearUndo {
        /// Список.
        list_id: Uuid,
        /// Удалённые позиции.
        item_ids: Vec<Uuid>,
        /// Список открыт с экрана «Все списки». Старый токен без поля
        /// читается как список из меню.
        #[serde(default)]
        from_lists: bool,
    },
    /// Увеличить найденный при прямом добавлении дубликат до суммы.
    DuplicateIncrease {
        /// Существующая позиция.
        item_id: Uuid,
        /// Версия, которую видел пользователь.
        version: i32,
        /// Новое количество.
        quantity: f64,
        /// Остальные дубликаты, которые ещё ждут выбора.
        #[serde(default)]
        rest: Vec<DuplicateChoice>,
        /// Ожидающий черновик этого же добавления: кнопка «Открыть» в
        /// следующем баннере.
        #[serde(default)]
        draft_id: Option<Uuid>,
        /// Позиции, созданные этим добавлением: «↩️ Отменить» в следующем
        /// баннере. Старый токен без поля читается пустым.
        #[serde(default)]
        created_ids: Vec<Uuid>,
    },
    /// Отменить прямое добавление покупок: мягко удалить созданные позиции.
    AddedUndo {
        /// Позиции, созданные этим добавлением.
        item_ids: Vec<Uuid>,
        /// Ожидающий черновик этого же добавления: кнопка «Открыть» в
        /// баннере. Старый токен без поля читается как `None`.
        #[serde(default)]
        draft_id: Option<Uuid>,
    },
    /// Открыть ручной редактор с исходным текстом из баннера ошибки разбора.
    ManualEntry {
        /// Исходный текст сообщения (не длиннее 2000 символов).
        text: String,
    },
    /// Добавить найденный дубликат отдельной позицией.
    DuplicateSeparate {
        /// Список.
        list_id: Uuid,
        /// Название.
        title: String,
        /// Количество.
        quantity: f64,
        /// Единица.
        unit: Option<String>,
        /// Остальные дубликаты, которые ещё ждут выбора.
        #[serde(default)]
        rest: Vec<DuplicateChoice>,
        /// Ожидающий черновик этого же добавления: кнопка «Открыть» в
        /// следующем баннере.
        #[serde(default)]
        draft_id: Option<Uuid>,
        /// Позиции, созданные этим добавлением: «↩️ Отменить» в следующем
        /// баннере. Старый токен без поля читается пустым.
        #[serde(default)]
        created_ids: Vec<Uuid>,
    },
    /// Начать ввод поискового запроса.
    SearchStart,
    /// Открыть конструктор фильтров или сохранение вида.
    FilterOpen {
        /// Начальная спецификация фильтра.
        filter: Box<FilterSpec>,
        /// Экран возврата при отмене.
        back: Screen,
        /// Редактируемый сохранённый вид (`None` для нового).
        editing_view_id: Option<Uuid>,
        /// Сразу открыть сохранение вида.
        #[serde(default)]
        start_save: bool,
    },
    /// Действие внутри конструктора фильтров.
    Filter {
        /// Что сделать.
        act: FilterAct,
    },
    /// Удалить сохранённый вид после подтверждения.
    ViewDeleteDo {
        /// Идентификатор вида.
        view_id: Uuid,
    },
    /// Открыть режим массового выбора.
    BulkStart {
        /// Источник выборки.
        source: BulkSource,
        /// Экран возврата.
        back: Screen,
    },
    /// Действие внутри режима массового выбора.
    Bulk(BulkAct),
    /// Отменить массовую операцию из баннера.
    BulkUndo {
        /// Идентификатор массовой операции.
        bulk_operation_id: Uuid,
        /// Экран возврата.
        back: Screen,
    },
    /// Открыть форму переименования профиля.
    RenameStart,
    /// Открыть форму ввода времени напоминания.
    LeadStart {
        /// Цель: задачи или события (по умолчанию задачи для старых токенов).
        #[serde(default)]
        target: ReminderOffsetTarget,
    },
    /// Открыть форму ввода времени настройки уведомлений.
    TimeStart {
        /// Какое время редактируется.
        field: TimeField,
    },
    /// Выбрать часовой пояс пользователя.
    SetTimezone {
        /// IANA-идентификатор.
        zone: String,
    },
    /// Переключить настройку уведомлений.
    Toggle {
        /// Настройка.
        setting: Setting,
        /// Экран возврата (по умолчанию выбирается по настройке).
        #[serde(default)]
        back: Option<Box<Screen>>,
    },
    /// Выбрать время напоминания (устаревший токен открытой сессии).
    SetLead {
        /// Минут до срока.
        minutes: u16,
    },
    /// Переключить пресет смещения напоминаний для задач или событий.
    ToggleReminderOffset {
        /// Цель: задачи или события.
        target: ReminderOffsetTarget,
        /// Смещение в минутах.
        minutes: u16,
    },
    /// Сбросить смещения событий к наследованию от задач (`[]`).
    ResetEventOffsets,
    /// Задать минимальный приоритет задач для напоминаний.
    SetReminderMinPriority {
        /// Порог приоритета.
        priority: ReminderMinPriority,
    },
    /// Задать интервал повтора просроченных задач (часы).
    SetOverdueRepeatHours {
        /// Интервал в часах (`4 | 12 | 24`).
        hours: u16,
    },
    /// Задать максимальное число повторов просроченных задач (`1..=3`).
    SetOverdueRepeatMax {
        /// Максимум повторов.
        max: u8,
    },
    /// Задать минимальный приоритет задач для повторов просроченных.
    SetOverdueMinPriority {
        /// Порог приоритета.
        priority: ReminderMinPriority,
    },
    /// Выбрать сохранённый вид для сводки (`None` — стандартная сводка).
    SetDigestView {
        /// Идентификатор сохранённого вида.
        view_id: Option<Uuid>,
    },
    /// Создать приглашение.
    InviteCreate,
    /// Отозвать приглашение.
    InviteRevoke {
        /// Приглашение.
        invite_id: Uuid,
    },
    /// Отозвать API-токен.
    RevokeToken {
        /// Токен.
        token_id: Uuid,
    },
    /// Выпустить токен для Home Assistant.
    IssueHaToken,
    /// Удалить сообщение с одноразовым секретом.
    DismissSecret,
    /// Подтвердить удаление участника.
    MemberRemoveAsk {
        /// Участник.
        user_id: Uuid,
    },
    /// Удалить участника.
    MemberRemove {
        /// Участник.
        user_id: Uuid,
    },
    /// Подтвердить передачу владения.
    TransferAsk {
        /// Новый владелец.
        user_id: Uuid,
    },
    /// Передать владение.
    Transfer {
        /// Новый владелец.
        user_id: Uuid,
    },
    /// Подтвердить выход.
    LeaveAsk,
    /// Выйти из household.
    Leave,
    /// Начать удаление household.
    HouseholdDeleteStart,
    /// Выбрать часовой пояс при онбординге.
    OnboardZone {
        /// IANA-идентификатор.
        zone: String,
    },
    /// Отложить напоминание.
    Snooze {
        /// Элемент.
        item_id: Uuid,
        /// Вариант.
        until: SnoozeUntil,
        /// Версия на момент выпуска; старый токен без поля её не проверяет.
        #[serde(default)]
        version: Option<i32>,
    },
    /// Завершить задачу из уведомления.
    NoticeComplete {
        /// Элемент.
        item_id: Uuid,
        /// Версия.
        version: i32,
    },
    /// Открыть задачу из уведомления.
    NoticeOpen {
        /// Элемент.
        item_id: Uuid,
    },
    /// «🗑 Убрать» из уведомления: удалить сообщение, не меняя задачу или
    /// событие.
    NoticeClose,
    /// Открыть быстрый выбор начала события из напоминания.
    NoticeMove {
        /// Событие.
        item_id: Uuid,
    },
    /// Отменить завершение из уведомления.
    NoticeUndo {
        /// Элемент.
        item_id: Uuid,
    },
    /// Касание строки сводки: выполнить открытое вхождение или отменить
    /// выполненное (0019, решение 2). Обработчик — `notify::digest_toggle`.
    DigestToggle {
        /// Доставка сводки: по ней находится снимок состава.
        delivery_id: Uuid,
        /// Элемент.
        item_id: Uuid,
        /// Версия задачи на момент отрисовки.
        version: i32,
    },
    /// «Показать ещё» в сводке по сохранённому виду: проверяет видимость вида в
    /// момент клика и открывает `Screen::SavedView` либо `fallback` без ошибки.
    DigestMore {
        /// Сохранённый вид, по которому собрана сводка.
        view_id: Uuid,
        /// Запасной экран, если вид к моменту клика удалён или скрыт.
        fallback: Box<Screen>,
    },
    /// Перелистнуть сводное сообщение после тихих часов.
    BatchPage {
        /// Сводное сообщение.
        batch_id: Uuid,
        /// Страница с нуля.
        page: u32,
    },
    /// Завершить задачу из блока сводного сообщения.
    BatchComplete {
        /// Сводное сообщение.
        batch_id: Uuid,
        /// Элемент.
        item_id: Uuid,
        /// Версия на момент выпуска.
        version: i32,
    },
    /// Отложить задачу из блока сводного сообщения на час.
    BatchSnooze {
        /// Сводное сообщение.
        batch_id: Uuid,
        /// Элемент.
        item_id: Uuid,
        /// Версия на момент выпуска; старый токен без поля её не проверяет.
        #[serde(default)]
        version: Option<i32>,
    },
    /// Открыть задачу из блока сводного сообщения.
    BatchOpen {
        /// Сводное сообщение.
        batch_id: Uuid,
        /// Элемент.
        item_id: Uuid,
    },
    /// Открыть быстрый выбор начала события из блока сводного сообщения.
    BatchMove {
        /// Сводное сообщение.
        batch_id: Uuid,
        /// Событие.
        item_id: Uuid,
    },
    /// Завершить все ещё открытые задачи сводного сообщения.
    ///
    /// Входят и блоки, уже отложенные кнопкой «На час»: задача выполнена, а её
    /// snooze-доставка отменяется планировщиком как устаревшая. Блоки
    /// «Выполнено», «Задача удалена» и «Список в архиве» не трогаются.
    BatchCompleteAll {
        /// Сводное сообщение.
        batch_id: Uuid,
    },
    /// Отложить все ещё открытые задачи сводного сообщения на час.
    ///
    /// Блоки, у которых уже есть свой snooze, не откладываются повторно.
    BatchSnoozeAll {
        /// Сводное сообщение.
        batch_id: Uuid,
    },
    /// Обновить текущий экран.
    Refresh,
    /// Исправить элемент черновика в форме.
    DraftEdit {
        /// Черновик.
        draft_id: Uuid,
        /// Номер элемента с нуля.
        index: usize,
    },
    /// Убрать элемент из черновика.
    DraftRemove {
        /// Черновик.
        draft_id: Uuid,
        /// Номер элемента с нуля.
        index: usize,
    },
    /// Выбрать исполнителя в ответ на уточняющий вопрос.
    DraftAssign {
        /// Черновик.
        draft_id: Uuid,
        /// Номер элемента с нуля.
        index: usize,
        /// Выбранный участник.
        user_id: Uuid,
    },
    /// Выбрать «сегодня» или «завтра» в ответ на вопрос о дате.
    DraftDue {
        /// Черновик.
        draft_id: Uuid,
        /// Номер элемента с нуля.
        index: usize,
        /// Какой день выбрать.
        choice: DueChoice,
    },
    /// Открыть редактор правки сразу на поле срока.
    DraftEditDue {
        /// Черновик.
        draft_id: Uuid,
        /// Номер элемента с нуля.
        index: usize,
    },
    /// Выбрать список в ответ на уточняющий вопрос.
    DraftList {
        /// Черновик.
        draft_id: Uuid,
        /// Номер элемента с нуля.
        index: usize,
        /// Выбранный список.
        list_id: Uuid,
    },
    /// Ответить «Весь день» на вопрос о времени.
    DraftAllDay {
        /// Черновик.
        draft_id: Uuid,
        /// Номер элемента с нуля.
        index: usize,
    },
    /// Открыть ввод времени текстом в ответ на вопрос о времени.
    DraftTime {
        /// Черновик.
        draft_id: Uuid,
        /// Номер элемента с нуля.
        index: usize,
    },
    /// Сохранить все элементы черновика.
    DraftSave {
        /// Черновик.
        draft_id: Uuid,
    },
    /// Отказаться от черновика.
    DraftCancel {
        /// Черновик.
        draft_id: Uuid,
    },
    /// Отменить сохранённый capture целиком.
    DraftUndo {
        /// Черновик.
        draft_id: Uuid,
    },
    /// Выбрать личный режим сортировки списка покупок.
    ShoppingSetMode {
        /// Список покупок.
        list_id: Uuid,
        /// Список открыт с экрана «Все списки».
        #[serde(default)]
        from_lists: bool,
        /// Режим сортировки.
        mode: ShoppingSortMode,
    },
    /// Открыть форму ввода названия отдела или магазина.
    ShoppingTextStart {
        /// Цель формы.
        target: ShoppingTextTarget,
        /// Экран возврата.
        back: Screen,
    },
    /// Сдвинуть отдел покупок вверх или вниз в общем порядке household.
    ShoppingCategoryMove {
        /// Идентификатор отдела.
        category_id: Uuid,
        /// `true` — выше, `false` — ниже.
        up: bool,
        /// Экран возврата карточки отдела.
        back: Screen,
    },
    /// Удалить отдел покупок после подтверждения.
    ShoppingCategoryDelete {
        /// Идентификатор отдела.
        category_id: Uuid,
        /// Экран возврата.
        back: Screen,
    },
    /// Удалить магазин после подтверждения.
    ShoppingStoreDelete {
        /// Идентификатор магазина.
        store_id: Uuid,
        /// Экран возврата.
        back: Screen,
    },
    /// Выбрать отдел на экране порядка отделов магазина.
    ShoppingStoreOrderSelect {
        /// Идентификатор магазина.
        store_id: Uuid,
        /// Идентификатор выбранного отдела.
        category_id: Uuid,
        /// Текущая страница с нуля.
        #[serde(default)]
        page: u32,
        /// Экран возврата.
        back: Screen,
    },
    /// Сдвинуть выбранный отдел вверх или вниз в порядке отделов магазина.
    ShoppingStoreOrderMove {
        /// Идентификатор магазина.
        store_id: Uuid,
        /// Идентификатор сдвигаемого отдела.
        category_id: Uuid,
        /// `true` — выше, `false` — ниже.
        up: bool,
        /// Текущая страница с нуля.
        #[serde(default)]
        page: u32,
        /// Экран возврата.
        back: Screen,
    },
    /// Быстро задать или снять отдел покупки с карточки.
    ItemSetCategory {
        /// Идентификатор элемента.
        item_id: Uuid,
        /// Версия, которую видел пользователь.
        version: i32,
        /// Идентификатор отдела (`None` — «Без категории»).
        category_id: Option<Uuid>,
        /// Экран возврата (`Screen::Item`).
        back: Screen,
    },
}

/// Цель формы ввода названия отдела или магазина.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "target", content = "id", rename_all = "snake_case")]
pub enum ShoppingTextTarget {
    /// Создание нового отдела.
    NewCategory,
    /// Переименование существующего отдела.
    RenameCategory(Uuid),
    /// Создание нового магазина.
    NewStore,
    /// Переименование существующего магазина.
    RenameStore(Uuid),
}

/// Цель настройки смещений напоминаний (задачи или события).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderOffsetTarget {
    /// Смещения для задач.
    #[default]
    Tasks,
    /// Смещения для событий.
    Events,
}

/// Настройка, которую можно переключить.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Setting {
    /// Напоминания.
    Reminders,
    /// Напоминание накануне для вседневных задач и событий.
    AllDayEve,
    /// Повторные напоминания по просроченным задачам.
    OverdueRepeat,
    /// Утренняя сводка.
    Digest,
    /// Состав утренней сводки.
    DigestScope,
    /// Пропускать пустую сводку.
    DigestSkipEmpty,
    /// Вечерняя сводка на завтра.
    EveningDigest,
    /// Уведомления о назначении.
    Assignment,
    /// Тихие часы.
    QuietHours,
    /// Срочные задачи обходят тихие часы.
    UrgentBypassQuietHours,
}

/// Время настройки уведомлений, которое вводится текстом.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeField {
    /// Время утренней сводки.
    Digest,
    /// Время вечерней сводки.
    EveningDigest,
    /// Время вседневного напоминания.
    AllDay,
    /// Время напоминания накануне для вседневных задач/событий.
    AllDayEve,
    /// Начало тихих часов.
    QuietStart,
    /// Конец тихих часов.
    QuietEnd,
}

/// На сколько отложить напоминание.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnoozeUntil {
    /// На 15 минут.
    FifteenMinutes,
    /// На час.
    OneHour,
    /// На 3 часа.
    ThreeHours,
    /// До завтра в пользовательское время вседневных напоминаний.
    TomorrowMorning,
}

impl Action {
    /// Имя действия для диагностики в `callback_tokens.action`.
    pub fn name(&self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|value| {
                value
                    .get("a")
                    .and_then(|name| name.as_str().map(str::to_owned))
            })
            .unwrap_or_else(|| "unknown".to_owned())
    }

    /// Версия ресурса, на которую рассчитано действие.
    pub fn version(&self) -> Option<i32> {
        match self {
            Self::Complete { version, .. }
            | Self::Reopen { version, .. }
            | Self::DueSet { version, .. }
            | Self::DueText { version, .. }
            | Self::NoticeComplete { version, .. }
            | Self::DigestToggle { version, .. }
            | Self::BatchComplete { version, .. }
            | Self::DuplicateIncrease { version, .. }
            | Self::ItemSetCategory { version, .. } => Some(*version),
            Self::Snooze { version, .. } | Self::BatchSnooze { version, .. } => *version,
            Self::Form {
                act: FormAct::Increase { version, .. },
            } => Some(*version),
            _ => None,
        }
    }
}

/// Подзадача в черновике.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubtaskDraft {
    /// Название.
    pub title: String,
    /// Выполнена.
    pub done: bool,
}

/// Повторение в черновике.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecurrenceDraft {
    /// Частота.
    pub freq: RecurrenceFreq,
    /// Интервал 1..365.
    pub interval: i16,
    /// Дни недели ISO для weekly.
    pub weekdays: Vec<i16>,
    /// Правило месяца для monthly.
    pub month_rule: Option<MonthRule>,
}

/// Черновик элемента, который заполняет форма.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ItemDraft {
    /// Название.
    pub title: String,
    /// Заметка.
    pub notes: Option<String>,
    /// Дата срока.
    pub date: Option<NaiveDate>,
    /// Время срока; без даты не имеет смысла.
    pub time: Option<NaiveTime>,
    /// Приоритет.
    pub priority: ItemPriority,
    /// Исполнитель.
    pub assignee: Option<Uuid>,
    /// Теги.
    pub tags: Vec<String>,
    /// Подзадачи.
    pub subtasks: Vec<SubtaskDraft>,
    /// Повторение.
    pub recurrence: Option<RecurrenceDraft>,
    /// Количество.
    pub quantity: Option<f64>,
    /// Единица измерения.
    pub unit: Option<String>,
    /// Дата конца события (включительно).
    #[serde(default)]
    pub end_date: Option<NaiveDate>,
    /// Время конца события; без даты относится ко дню начала.
    #[serde(default)]
    pub end_time: Option<NaiveTime>,
    /// Отдел покупки (`Missing` — автокатегоризация, `Null` — без категории).
    #[serde(default, skip_serializing_if = "Field::is_missing")]
    pub category_id: Field<Uuid>,
    /// Режим индивидуальных напоминаний.
    #[serde(default)]
    pub reminder_mode: ItemReminderMode,
    /// Пользовательские смещения напоминаний для режима `Custom` (минуты).
    #[serde(default)]
    pub reminder_offsets: Vec<u16>,
    /// Точное время разового напоминания.
    #[serde(default)]
    pub remind_at: Option<DateTime<Utc>>,
}

impl ItemDraft {
    /// Черновик по существующему элементу.
    pub fn from_item(item: &Item, timezone: Tz) -> Self {
        Self::from_snapshot(&ItemSnapshot::from_item(item), timezone)
    }

    /// Черновик по снимку значений элемента.
    pub fn from_snapshot(snapshot: &ItemSnapshot, timezone: Tz) -> Self {
        let (date, time) = match (snapshot.due_at, snapshot.due_date) {
            (Some(at), _) => {
                let local = at.with_timezone(&timezone);
                (Some(local.date_naive()), Some(local.time()))
            }
            (None, date) => (date, None),
        };
        let (end_date, end_time) = match (snapshot.end_at, snapshot.end_date) {
            (Some(at), _) => {
                let local = at.with_timezone(&timezone);
                (Some(local.date_naive()), Some(local.time()))
            }
            (None, date) => (date, None),
        };
        Self {
            title: snapshot.title.clone(),
            notes: snapshot.notes.clone(),
            date,
            time,
            priority: snapshot.priority,
            assignee: snapshot.assignee,
            tags: snapshot.tags.clone(),
            subtasks: snapshot.subtasks.clone(),
            recurrence: snapshot.recurrence.as_ref().map(RecurrenceDraft::from_rule),
            quantity: snapshot.quantity,
            unit: snapshot.unit.clone(),
            end_date,
            end_time,
            category_id: snapshot.category_id.map_or(Field::Null, Field::Value),
            reminder_mode: snapshot.reminder_mode,
            reminder_offsets: snapshot.reminder_offsets.clone().unwrap_or_default(),
            remind_at: snapshot.remind_at,
        }
    }

    /// Срок для домена: (со временем, на весь день).
    #[allow(clippy::type_complexity)]
    pub fn due(
        &self,
        timezone: Tz,
    ) -> Result<(Option<chrono::DateTime<chrono::Utc>>, Option<NaiveDate>), DomainError> {
        match (self.date, self.time) {
            (Some(date), Some(time)) => Ok((Some(resolve_local(timezone, date, time)?), None)),
            (Some(date), None) => Ok((None, Some(date))),
            (None, _) => Ok((None, None)),
        }
    }

    /// Конец события для домена: (со временем, на весь день).
    ///
    /// Время без даты относится ко дню начала, а если оно не позже времени
    /// начала — к следующему дню (design, решение 7). Дату без времени у
    /// события со временем редактор отклоняет до записи, поэтому здесь она
    /// остаётся датой и показывается датой, а не полуночью. Без начала конца
    /// тоже нет: сохранение события без начала отклоняется отдельно.
    #[allow(clippy::type_complexity)]
    pub fn end(
        &self,
        timezone: Tz,
    ) -> Result<(Option<chrono::DateTime<chrono::Utc>>, Option<NaiveDate>), DomainError> {
        if self.end_date.is_none() && self.end_time.is_none() {
            return Ok((None, None));
        }
        match (self.date, self.time) {
            (Some(start_date), Some(start_time)) => {
                let Some(end_time) = self.end_time else {
                    return Ok((None, self.end_date));
                };
                // Правило времени конца без даты общее с разбором и доменом:
                // время относится ко дню начала, а не позже начала — к
                // следующему дню.
                let date = self
                    .end_date
                    .unwrap_or_else(|| end_day(start_date, Some(start_time), end_time));
                Ok((Some(resolve_local(timezone, date, end_time)?), None))
            }
            // У вседневного начала конец тоже вседневный: время без даты
            // относится к дню начала.
            (Some(start_date), None) => Ok((None, Some(self.end_date.unwrap_or(start_date)))),
            (None, _) => Ok((None, None)),
        }
    }

    /// Вход домена для создания элемента.
    pub fn to_new_item(
        &self,
        list_id: Uuid,
        timezone: Tz,
        kind: ListKind,
    ) -> Result<NewItem, DomainError> {
        let (due_at, due_date) = self.due(timezone)?;
        let (end_at, end_date) = self.end(timezone)?;
        // У события нет количества и единицы: это поля покупки.
        let shopping = !matches!(kind, ListKind::Tasks | ListKind::Events);
        let supports_reminders = matches!(kind, ListKind::Tasks | ListKind::Events);
        let reminder_mode = (supports_reminders && self.reminder_mode != ItemReminderMode::Default)
            .then_some(self.reminder_mode);
        let reminder_offsets = (supports_reminders
            && self.reminder_mode == ItemReminderMode::Custom)
            .then(|| self.reminder_offsets.clone());
        let remind_at = (supports_reminders && self.reminder_mode != ItemReminderMode::Mute)
            .then_some(self.remind_at)
            .flatten();
        Ok(NewItem {
            list_id,
            title: self.title.clone(),
            notes: self.notes.clone(),
            priority: self.priority,
            due_at,
            due_date,
            end_at,
            end_date,
            assignee_user_id: self.assignee,
            source: crate::domain::models::ItemSource::Telegram,
            quantity: shopping.then(|| self.quantity.unwrap_or(1.0)),
            unit: shopping.then(|| self.unit.clone()).flatten(),
            tags: self.tags.clone(),
            subtasks: self.subtask_inputs(),
            recurrence: self.recurrence_input(timezone),
            category_id: if kind == ListKind::Shopping {
                self.category_id.clone()
            } else {
                Field::Missing
            },
            reminder_mode,
            reminder_offsets,
            remind_at,
        })
    }

    fn subtask_inputs(&self) -> Vec<SubtaskInput> {
        self.subtasks
            .iter()
            .map(|subtask| SubtaskInput {
                title: subtask.title.clone(),
                status: subtask.done.then_some(ItemStatus::Done),
            })
            .collect()
    }

    fn recurrence_input(&self, timezone: Tz) -> Option<RecurrenceInput> {
        self.recurrence.as_ref().map(|rule| RecurrenceInput {
            freq: rule.freq,
            interval: Some(rule.interval),
            byweekday: rule.weekdays.clone(),
            until: None,
            timezone: Some(timezone.name().to_owned()),
            anchor_date: None,
            month_rule: rule.month_rule,
        })
    }

    /// Патч, который меняет только поля шага `step`.
    pub fn patch_for(&self, step: Step, timezone: Tz) -> Result<ItemPatch, DomainError> {
        let mut patch = ItemPatch::default();
        match step {
            Step::Title => patch.title = Some(self.title.clone()),
            Step::Due | Step::DueText => {
                let (due_at, due_date) = self.due(timezone)?;
                patch.due_at = due_at.map_or(Field::Null, Field::Value);
                patch.due_date = due_date.map_or(Field::Null, Field::Value);
                // Оба поля сразу задавать нельзя: пустое остаётся нетронутым.
                if due_at.is_some() {
                    patch.due_date = Field::Missing;
                } else if due_date.is_some() {
                    patch.due_at = Field::Missing;
                }
            }
            Step::End | Step::EndText => {
                // Снятие конца зависит от текущего элемента: патч собирает
                // `apply_end_patch`, чтобы не передавать `null` в оба поля.
            }
            Step::Priority => patch.priority = Some(self.priority),
            Step::Assignee => {
                patch.assignee_user_id = self.assignee.map_or(Field::Null, Field::Value);
            }
            Step::Tags | Step::NewTag => patch.tags = Some(self.tags.clone()),
            Step::Subtasks => patch.subtasks = Some(self.subtask_inputs()),
            Step::Recurrence | Step::Weekdays | Step::MonthRule | Step::Interval => {
                patch.recurrence = self
                    .recurrence_input(timezone)
                    .map_or(Field::Null, Field::Value);
            }
            Step::Quantity => patch.quantity = self.quantity.map_or(Field::Null, Field::Value),
            Step::Unit => patch.unit = self.unit.clone().map_or(Field::Null, Field::Value),
            Step::Category => patch.category_id = self.category_id.clone(),
            Step::Reminder | Step::RemindAtText => {
                patch.reminder_mode = Field::Value(self.reminder_mode);
                match self.reminder_mode {
                    ItemReminderMode::Mute => {
                        patch.reminder_offsets = Field::Missing;
                        patch.remind_at = Field::Missing;
                    }
                    ItemReminderMode::Default => {
                        patch.reminder_offsets = Field::Missing;
                        patch.remind_at = self.remind_at.map_or(Field::Null, Field::Value);
                    }
                    ItemReminderMode::Custom => {
                        patch.reminder_offsets = Field::Value(self.reminder_offsets.clone());
                        patch.remind_at = self.remind_at.map_or(Field::Null, Field::Value);
                    }
                }
            }
            Step::Notes => patch.notes = self.notes.clone().map_or(Field::Null, Field::Value),
            Step::List => {}
        }
        Ok(patch)
    }
}

impl RecurrenceDraft {
    /// Черновик по сохранённому правилу.
    pub fn from_rule(rule: &Recurrence) -> Self {
        Self {
            freq: rule.freq,
            interval: rule.interval,
            weekdays: rule.byweekday.clone(),
            month_rule: rule.month_rule,
        }
    }

    /// Правило с настройками по умолчанию для выбранной частоты.
    pub fn new(freq: RecurrenceFreq, today_weekday: i16) -> Self {
        Self {
            freq,
            interval: 1,
            weekdays: if freq == RecurrenceFreq::Weekly {
                vec![today_weekday]
            } else {
                Vec::new()
            },
            month_rule: (freq == RecurrenceFreq::Monthly).then_some(MonthRule::AnchorDay),
        }
    }
}

/// Форма, которую хранит `conversation_states`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "form", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // форма живёт до одного обновления
pub enum Form {
    /// Онбординг нового household.
    Onboarding {
        /// Название household после первого шага.
        name: Option<String>,
        /// Идентификатор действующего кода `owner_claim`, по которому открыт
        /// онбординг на пустой инсталляции. Старый JSON без поля читается как
        /// онбординг без ссылки.
        #[serde(default)]
        claim_id: Option<Uuid>,
    },
    /// Единый редактор существующего элемента или пункта черновика.
    Editor(Editor),
    /// Прежняя пошаговая форма или правка поля. В базе не создаётся; так
    /// читается сохранённый JSON `{"form":"create", …}` или
    /// `{"form":"edit", …}` и трактуется как истёкшая правка.
    #[serde(rename = "legacy_edit")]
    LegacyEdit,
    /// Ввод даты и времени для быстрого срока в карточке.
    DueText {
        /// Элемент.
        item_id: Uuid,
        /// Версия, которую видел пользователь.
        version: i32,
        /// Экран за карточкой.
        back: Screen,
    },
    /// Ожидание поискового запроса.
    Search,
    /// Конструктор расширенных фильтров и сохранённых видов.
    FilterBuilder(Box<FilterBuilder>),
    /// Режим массового выбора и действий.
    BulkSelect(Box<BulkSelect>),
    /// Новое имя пользователя.
    Rename,
    /// Подтверждение удаления household названием.
    DeleteHousehold,
    /// Своё время напоминания в минутах.
    Lead {
        /// Цель: задачи или события (`Tasks` по умолчанию для старых `conversation_states`).
        #[serde(default)]
        target: ReminderOffsetTarget,
    },
    /// Время настройки уведомлений в формате `HH:MM`.
    Time {
        /// Какое время редактируется.
        field: TimeField,
    },
    /// Ввод времени для уточнения в черновике, формат `HH:MM`.
    DraftTime {
        /// Черновик.
        draft_id: Uuid,
        /// Номер элемента с нуля.
        index: usize,
    },
    /// Ввод даты начала для уточнения в черновике: экран выбора даты события
    /// без формы правки элемента (полноценный редактор события — 8.3).
    DraftDue {
        /// Черновик.
        draft_id: Uuid,
        /// Номер элемента с нуля.
        index: usize,
    },
    /// Ввод названия отдела или магазина покупок.
    ShoppingText {
        /// Что создаём или переименовываем.
        target: ShoppingTextTarget,
        /// Куда вернуться после сохранения или отмены.
        back: Screen,
    },
}

/// Позиция, которая уже есть в списке.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Duplicate {
    /// Существующая позиция.
    pub item_id: Uuid,
    /// Её название.
    pub title: String,
    /// Количество.
    pub quantity: Option<f64>,
    /// Единица.
    pub unit: Option<String>,
    /// Версия.
    pub version: i32,
}

impl Duplicate {
    /// Найти открытую позицию с тем же названием: правило редактора покупки.
    pub fn find<'a>(items: impl IntoIterator<Item = &'a Item>, title: &str) -> Option<Self> {
        let wanted = title.trim().to_lowercase();
        items
            .into_iter()
            .find(|item| {
                item.status == ItemStatus::Open && item.title.trim().to_lowercase() == wanted
            })
            .map(|item| Self {
                item_id: item.id,
                title: item.title.clone(),
                quantity: item.quantity,
                unit: item.unit.clone(),
                version: item.version,
            })
    }

    /// Количество после «Увеличить»: сумма при совпадающей единице и лимите.
    pub fn increase_total(&self, quantity: f64, unit: Option<&str>) -> Option<f64> {
        let existing = self.quantity?;
        let same_unit = unit.or(Some("шт")).map(str::to_lowercase)
            == self.unit.as_deref().map(str::to_lowercase);
        if !same_unit {
            return None;
        }
        let total = existing + quantity;
        (total <= MAX_INPUT_QUANTITY).then_some(total)
    }

    /// Подпись кнопки «Увеличить».
    pub fn increase_label(&self, total: f64) -> String {
        format!(
            "➕ Увеличить до {}",
            ru::quantity_label(total, self.unit.as_deref())
        )
    }

    /// Подпись кнопки «Добавить отдельно».
    pub fn separate_label(&self) -> &'static str {
        "📄 Добавить отдельно"
    }
}

/// Дубликат, который не сохраняется до выбора пользователя.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DuplicateChoice {
    /// Существующая открытая позиция.
    pub existing: Duplicate,
    /// Название из разбора.
    pub title: String,
    /// Количество из разбора.
    pub quantity: f64,
    /// Единица из разбора; `None` — при отдельном добавлении возьмётся «шт».
    pub unit: Option<String>,
}

impl DuplicateChoice {
    /// Количество после «Увеличить» для этого выбора.
    pub fn increase_total(&self) -> Option<f64> {
        let unit = self.unit.as_deref().or(self.existing.unit.as_deref());
        self.existing.increase_total(self.quantity, unit)
    }

    /// Кнопки выбора для одного дубликата; остальные переносятся в действии.
    pub fn buttons(
        &self,
        list_id: Uuid,
        rest: Vec<Self>,
        draft_id: Option<Uuid>,
        created_ids: &[Uuid],
    ) -> Vec<Button<Action>> {
        let mut buttons = Vec::new();
        if let Some(total) = self.increase_total() {
            buttons.push(button(
                self.existing.increase_label(total),
                Action::DuplicateIncrease {
                    item_id: self.existing.item_id,
                    version: self.existing.version,
                    quantity: total,
                    rest: rest.clone(),
                    draft_id,
                    created_ids: created_ids.to_vec(),
                },
            ));
        }
        buttons.push(button(
            self.existing.separate_label(),
            Action::DuplicateSeparate {
                list_id,
                title: self.title.clone(),
                quantity: self.quantity,
                unit: self.unit.clone(),
                rest,
                draft_id,
                created_ids: created_ids.to_vec(),
            },
        ));
        buttons
    }
}

/// Разделить новые позиции на создаваемые и дубликаты уже существующих.
///
/// Дубликатом считается открытая позиция с тем же названием: количество
/// суммируется, если совпадает единица. Позиции этого пакета между собой не
/// сравниваются: вызывающая сторона добавляет созданные позиции в `existing`
/// перед следующей проверкой, как и раньше.
pub fn plan_additions(
    existing: &[Item],
    new_items: Vec<NewItem>,
) -> (Vec<NewItem>, Vec<DuplicateChoice>) {
    let mut to_create: Vec<NewItem> = Vec::new();
    let mut duplicates: Vec<DuplicateChoice> = Vec::new();
    for new_item in new_items {
        if let Some(existing_item) = Duplicate::find(existing, &new_item.title) {
            add_duplicate(&mut duplicates, existing_item, &new_item);
        } else {
            to_create.push(new_item);
        }
    }
    (to_create, duplicates)
}

/// Слить выбор дубликата в накопленный список по тому же названию и единице.
pub fn merge_duplicate_choice(duplicates: &mut Vec<DuplicateChoice>, choice: DuplicateChoice) {
    let effective_unit = choice.unit.as_deref().or(choice.existing.unit.as_deref());
    if let Some(pending) = duplicates.iter_mut().find(|pending| {
        pending.existing.item_id == choice.existing.item_id
            && same_unit(
                pending.unit.as_deref().or(pending.existing.unit.as_deref()),
                effective_unit,
            )
    }) {
        pending.quantity += choice.quantity;
    } else {
        duplicates.push(choice);
    }
}

/// Слить ещё одну позицию в выбор дубликата с тем же названием и единицей.
fn add_duplicate(duplicates: &mut Vec<DuplicateChoice>, existing: Duplicate, new_item: &NewItem) {
    merge_duplicate_choice(
        duplicates,
        DuplicateChoice {
            existing,
            title: new_item.title.clone(),
            quantity: new_item.quantity.unwrap_or(1.0),
            unit: new_item.unit.clone(),
        },
    );
}

/// Кнопка «Отменить» созданные позиции, если они есть.
fn undo_button(created_ids: &[Uuid], draft_id: Option<Uuid>) -> Option<Button<Action>> {
    (!created_ids.is_empty()).then(|| {
        button(
            "↩️ Отменить",
            Action::AddedUndo {
                item_ids: created_ids.to_vec(),
                draft_id,
            },
        )
    })
}

/// Ряд «Открыть» ожидающего черновика.
fn draft_row(draft_id: Uuid) -> Vec<Button<Action>> {
    vec![button(
        "Открыть",
        Action::Go {
            to: Screen::Draft { draft_id },
        },
    )]
}

/// Ряды баннера прямого добавления без дубликатов: отмена созданных позиций и
/// «Открыть» ожидающего черновика. Списка здесь нет, поэтому фиктивный
/// `list_id` не нужен.
pub(super) fn status_rows(
    created_ids: &[Uuid],
    draft_id: Option<Uuid>,
) -> Vec<Vec<Button<Action>>> {
    let mut rows = Vec::new();
    if let Some(button) = undo_button(created_ids, draft_id) {
        rows.push(vec![button]);
    }
    if let Some(draft_id) = draft_id {
        rows.push(draft_row(draft_id));
    }
    rows
}

/// Ряды кнопок баннера прямого добавления: дубликаты и отмена созданных
/// позиций, а «Открыть» — отдельным последним рядом, чтобы кнопки не
/// обрезались по ширине.
pub fn addition_rows(
    duplicates: &[DuplicateChoice],
    list_id: Uuid,
    created_ids: &[Uuid],
    draft_id: Option<Uuid>,
) -> Vec<Vec<Button<Action>>> {
    let mut rows = Vec::new();
    let mut row = duplicates
        .split_first()
        .map(|(first, rest)| first.buttons(list_id, rest.to_vec(), draft_id, created_ids))
        .unwrap_or_default();
    if let Some(button) = undo_button(created_ids, draft_id) {
        row.push(button);
    }
    if !row.is_empty() {
        rows.push(row);
    }
    if let Some(draft_id) = draft_id {
        rows.push(draft_row(draft_id));
    }
    rows
}

/// Экран списка по текущему экрану: тот же список сохраняет страницу и режим,
/// иначе открывается первая страница обычного списка.
pub fn list_screen(current: Option<&Screen>, list_id: Uuid) -> Screen {
    if let Some(Screen::List {
        list_id: current_id,
        page,
        edit,
        from_lists,
    }) = current
        && *current_id == list_id
    {
        return Screen::List {
            list_id,
            page: *page,
            edit: *edit,
            from_lists: *from_lists,
        };
    }
    Screen::List {
        list_id,
        page: 0,
        edit: false,
        from_lists: false,
    }
}

/// Совпадают ли единицы измерения для слияния дубликатов.
pub fn same_unit(left: Option<&str>, right: Option<&str>) -> bool {
    let fold = |value: &str| value.trim().to_lowercase().replace('ё', "е");
    match (left, right) {
        (Some(left), Some(right)) => fold(left) == fold(right),
        (None, None) => true,
        _ => false,
    }
}

/// Сообщение о дубликатах, которые ещё ждут выбора.
pub fn duplicate_notice(duplicates: &[DuplicateChoice]) -> Option<String> {
    let next = duplicates.first()?;
    let more = duplicates.len().saturating_sub(1);
    if more == 0 {
        Some(format!("Уже в списке: «{}».", next.title))
    } else {
        Some(format!("Уже в списке: «{}» (и ещё {more}).", next.title))
    }
}

/// Единый редактор существующего элемента.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Editor {
    /// Что правим.
    pub target: EditorTarget,
    /// Текущие значения полей.
    pub draft: ItemDraft,
    /// Поля, которые пользователь менял.
    pub touched: BTreeSet<EditorField>,
    /// Открытый экран поля; `None` — сам редактор.
    pub field: Option<Step>,
    /// Родительский экран поля, если открыт его подэкран (например,
    /// «Другой интервал» из повторения).
    #[serde(default)]
    pub field_back: Option<Step>,
    /// Снимок черновика на момент открытия поля: «Назад» без изменения поля
    /// возвращает его.
    #[serde(default)]
    pub field_backup: Option<ItemDraft>,
    /// Список, выбранный в редакторе.
    pub list_id: Uuid,
    /// Последняя ошибка ввода.
    pub error: Option<String>,
    /// Поля, по которым при сохранении обнаружен конфликт.
    #[serde(default)]
    pub conflict: Option<BTreeSet<EditorField>>,
    /// Снимок текущего значения, показанный на экране конфликта: «Оставить
    /// мой» сравнивает поля с ним, а не с более поздней правкой другого
    /// участника.
    #[serde(default)]
    pub conflict_seen: Option<Box<ItemSnapshot>>,
    /// Такая же позиция, найденная при сохранении покупки.
    #[serde(default)]
    pub duplicate: Option<Duplicate>,
    /// Страница списка отделов на шаге `Step::Category`.
    #[serde(default)]
    pub category_page: u32,
}

impl Form {
    /// Значение `conversation_states.kind`.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Onboarding { .. } => "onboarding",
            Self::Editor(_) => "editor",
            Self::LegacyEdit => "legacy_edit",
            Self::DueText { .. } => "due_text",
            Self::Search => "search",
            Self::FilterBuilder(_) => "filter_builder",
            Self::BulkSelect(_) => "bulk_select",
            Self::Rename => "rename",
            Self::DeleteHousehold => "delete_household",
            Self::Lead { .. } => "lead",
            Self::Time { .. } => "time",
            Self::DraftTime { .. } => "draft_time",
            Self::DraftDue { .. } => "draft_due",
            Self::ShoppingText { .. } => "shopping_text",
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn old_edit_callback_with_field_is_read() {
        let action: Action = serde_json::from_value(json!({
            "a": "edit",
            "item_id": Uuid::nil(),
            "field": "due",
            "back": {"t": "menu"},
        }))
        .expect("old edit token");
        assert_eq!(
            action,
            Action::Edit {
                item_id: Uuid::nil(),
                back: Screen::Menu,
            }
        );
    }

    #[test]
    fn snooze_actions_accept_old_tokens_without_a_version() {
        let snooze: Action = serde_json::from_value(json!({
            "a": "snooze",
            "item_id": Uuid::nil(),
            "until": "one_hour",
        }))
        .expect("old snooze token");
        assert_eq!(
            snooze,
            Action::Snooze {
                item_id: Uuid::nil(),
                until: SnoozeUntil::OneHour,
                version: None,
            }
        );
        assert_eq!(snooze.version(), None);

        let batch: Action = serde_json::from_value(json!({
            "a": "batch_snooze",
            "batch_id": Uuid::nil(),
            "item_id": Uuid::nil(),
        }))
        .expect("old batch snooze token");
        assert_eq!(
            batch,
            Action::BatchSnooze {
                batch_id: Uuid::nil(),
                item_id: Uuid::nil(),
                version: None,
            }
        );
        assert_eq!(batch.version(), None);
    }

    #[test]
    fn old_addition_undo_and_duplicate_tokens_are_read() {
        let undo: Action = serde_json::from_value(json!({
            "a": "added_undo",
            "item_ids": [Uuid::nil()],
        }))
        .expect("old added undo token");
        assert_eq!(
            undo,
            Action::AddedUndo {
                item_ids: vec![Uuid::nil()],
                draft_id: None,
            }
        );

        let increase: Action = serde_json::from_value(json!({
            "a": "duplicate_increase",
            "item_id": Uuid::nil(),
            "version": 3,
            "quantity": 2.0,
        }))
        .expect("old duplicate increase token");
        assert_eq!(
            increase,
            Action::DuplicateIncrease {
                item_id: Uuid::nil(),
                version: 3,
                quantity: 2.0,
                rest: Vec::new(),
                draft_id: None,
                created_ids: Vec::new(),
            }
        );

        let separate: Action = serde_json::from_value(json!({
            "a": "duplicate_separate",
            "list_id": Uuid::nil(),
            "title": "Хлеб",
            "quantity": 1.0,
        }))
        .expect("old duplicate separate token");
        assert_eq!(
            separate,
            Action::DuplicateSeparate {
                list_id: Uuid::nil(),
                title: "Хлеб".to_owned(),
                quantity: 1.0,
                unit: None,
                rest: Vec::new(),
                draft_id: None,
                created_ids: Vec::new(),
            }
        );
    }

    #[test]
    fn snooze_actions_carry_the_rendered_version() {
        for (until, expected) in [
            (SnoozeUntil::FifteenMinutes, "fifteen_minutes"),
            (SnoozeUntil::OneHour, "one_hour"),
            (SnoozeUntil::ThreeHours, "three_hours"),
            (SnoozeUntil::TomorrowMorning, "tomorrow_morning"),
        ] {
            let snooze = Action::Snooze {
                item_id: Uuid::nil(),
                until,
                version: Some(7),
            };
            let payload = serde_json::to_value(&snooze).expect("snooze payload");
            assert_eq!(payload["until"], json!(expected));
            assert_eq!(payload["version"], json!(7));
            assert_eq!(snooze.version(), Some(7));
            let roundtrip: Action = serde_json::from_value(payload).expect("snooze roundtrip");
            assert_eq!(roundtrip, snooze);
        }

        let batch = Action::BatchSnooze {
            batch_id: Uuid::nil(),
            item_id: Uuid::nil(),
            version: Some(9),
        };
        let payload = serde_json::to_value(&batch).expect("batch snooze payload");
        assert_eq!(payload["version"], json!(9));
        assert_eq!(batch.version(), Some(9));
    }

    #[test]
    fn digest_more_serializes_and_names_correctly() {
        let view_id = Uuid::now_v7();
        let action = Action::DigestMore {
            view_id,
            fallback: Box::new(Screen::Agenda {
                list: None,
                page: 0,
            }),
        };
        assert_eq!(action.name(), "digest_more");
        assert_eq!(action.version(), None);
        let payload = serde_json::to_value(&action).expect("digest_more payload");
        assert_eq!(payload["a"], json!("digest_more"));
        assert_eq!(payload["view_id"], json!(view_id));
        let roundtrip: Action = serde_json::from_value(payload).expect("digest_more roundtrip");
        assert_eq!(roundtrip, action);
    }

    #[test]
    fn digest_toggle_carries_the_rendered_version() {
        let action = Action::DigestToggle {
            delivery_id: Uuid::nil(),
            item_id: Uuid::nil(),
            version: 7,
        };
        let payload = serde_json::to_value(&action).expect("digest toggle payload");
        assert_eq!(payload["a"], json!("digest_toggle"));
        assert_eq!(payload["version"], json!(7));
        assert_eq!(action.version(), Some(7));

        let roundtrip: Action = serde_json::from_value(payload).expect("digest toggle roundtrip");
        assert_eq!(roundtrip, action);
    }

    #[test]
    fn old_new_target_with_list_id_is_read() {
        let target: EditorTarget = serde_json::from_value(json!({
            "target": "new",
            "list_id": Uuid::nil(),
            "kind": "tasks",
            "back": {"t": "menu"},
        }))
        .expect("old new target");
        assert_eq!(
            target,
            EditorTarget::New {
                kind: ListKind::Tasks,
                back: Screen::Menu,
            }
        );
    }

    #[test]
    fn first_contact_screen_cannot_represent_onboarding() {
        assert!(
            serde_json::from_value::<Screen>(json!({"t": "first_contact", "kind": "onboard"}))
                .is_err(),
            "an old onboarding screen must fall back instead of being rendered"
        );
        assert_eq!(
            serde_json::from_value::<Screen>(json!({"t": "first_contact", "kind": "ask_invite"}))
                .expect("ask invite screen"),
            Screen::FirstContact(FirstContactScreen::AskInvite)
        );
    }

    #[test]
    fn old_admin_command_screen_json_is_still_read() {
        assert_eq!(
            serde_json::from_value::<Screen>(json!({
                "t": "first_contact",
                "kind": "admin_command",
                "value": 123,
            }))
            .expect("the old admin command screen"),
            Screen::FirstContact(FirstContactScreen::AdminCommand(123))
        );
    }

    #[test]
    fn admin_command_hint_has_its_own_screen() {
        assert_eq!(
            FirstContactScreen::from_contact(FirstContact::AdminCommand {
                telegram_id: 123,
                admin_exists: false,
            }),
            Some(FirstContactScreen::AdminCommand(123))
        );
        assert_eq!(
            FirstContactScreen::from_contact(FirstContact::AdminCommand {
                telegram_id: 123,
                admin_exists: true,
            }),
            Some(FirstContactScreen::AdminCommandWithHint(123))
        );
        assert_eq!(
            FirstContactScreen::from_contact(FirstContact::ClaimOwner(Uuid::nil())),
            Some(FirstContactScreen::NotConfigured),
            "claim ownership is handled by the onboarding flow, not by a screen"
        );
    }

    #[test]
    fn onboarding_form_without_a_claim_id_is_read() {
        let form: Form =
            serde_json::from_value(json!({"form": "onboarding", "name": "Семья"})).expect("form");
        assert_eq!(
            form,
            Form::Onboarding {
                name: Some("Семья".to_owned()),
                claim_id: None,
            }
        );
    }

    #[test]
    fn trail_follows_depth_and_replaces_the_data_dependent_parent() {
        let list = Screen::List {
            list_id: Uuid::nil(),
            page: 0,
            edit: false,
            from_lists: false,
        };
        assert_eq!(Screen::Menu.depth(), 1);
        assert_eq!(list.depth(), 2);
        assert_eq!(list.trail("Задачи · 3", Some("Задачи")), "Задачи · 3");

        let card = Screen::Item {
            item_id: Uuid::nil(),
            back: Box::new(list.clone()),
            completion_id: None,
        };
        assert_eq!(card.depth(), 3);
        assert_eq!(
            card.trail("Оплатить интернет", Some("Задачи")),
            "Задачи › Оплатить интернет"
        );

        let confirm = Screen::ConfirmDelete {
            item_id: Uuid::nil(),
            back: Box::new(list),
        };
        assert_eq!(confirm.depth(), 3);
        assert_eq!(
            confirm.trail("Удалить «Оплатить интернет»?", Some("Задачи")),
            "Задачи › Удалить «Оплатить интернет»?"
        );

        let member = Screen::Member {
            user_id: Uuid::nil(),
        };
        assert_eq!(member.depth(), 4);
        assert_eq!(member.trail("Мария", None), "Настройки › Семья › Мария");
    }

    #[test]
    fn trail_is_clipped_to_sixty_characters() {
        let fits = "я".repeat(60);
        assert_eq!(Screen::Menu.trail(&fits, None), fits);

        let clipped = Screen::Menu.trail(&"я".repeat(61), None);
        assert_eq!(clipped.chars().count(), 60);
        assert_eq!(clipped, format!("{}…", "я".repeat(59)));
    }

    #[test]
    fn list_from_all_lists_is_deeper_and_keeps_the_lists_parent() {
        let list = Screen::List {
            list_id: Uuid::nil(),
            page: 0,
            edit: false,
            from_lists: true,
        };
        assert_eq!(list.depth(), 3);
        assert_eq!(list.trail("Задачи · 3", None), "Все списки › Задачи · 3");

        let card = Screen::Item {
            item_id: Uuid::nil(),
            back: Box::new(list),
            completion_id: None,
        };
        assert_eq!(card.depth(), 4);
        assert_eq!(
            card.trail("Оплатить интернет", Some("Задачи")),
            "Все списки › Задачи › Оплатить интернет"
        );
    }

    #[test]
    fn old_item_json_without_completion_is_read_as_a_plain_card() {
        let screen: Screen = serde_json::from_value(json!({
            "t": "item",
            "item_id": Uuid::nil(),
            "back": {"t": "menu"},
        }))
        .expect("legacy item screen");
        assert_eq!(
            screen,
            Screen::Item {
                item_id: Uuid::nil(),
                back: Box::new(Screen::Menu),
                completion_id: None,
            }
        );

        let action: Action = serde_json::from_value(json!({
            "a": "reopen",
            "item_id": Uuid::nil(),
            "version": 1,
            "back": {"t": "menu"},
        }))
        .expect("legacy reopen action");
        assert_eq!(
            action,
            Action::Reopen {
                item_id: Uuid::nil(),
                version: 1,
                back: Screen::Menu,
                completion_id: None,
            }
        );
    }

    #[test]
    fn old_list_json_without_origin_is_read_as_opened_from_menu() {
        let screen: Screen = serde_json::from_value(json!({
            "t": "list",
            "list_id": Uuid::nil(),
            "page": 0,
            "edit": false,
        }))
        .expect("legacy list screen");
        assert_eq!(
            screen,
            Screen::List {
                list_id: Uuid::nil(),
                page: 0,
                edit: false,
                from_lists: false,
            }
        );
    }

    #[test]
    fn old_clear_json_without_origin_is_read_as_opened_from_menu() {
        let confirm: Screen = serde_json::from_value(json!({
            "t": "confirm_clear",
            "list_id": Uuid::nil(),
        }))
        .expect("legacy confirm clear screen");
        assert_eq!(
            confirm,
            Screen::ConfirmClear {
                list_id: Uuid::nil(),
                from_lists: false,
            }
        );
        let cleared: Screen = serde_json::from_value(json!({
            "t": "cleared",
            "list_id": Uuid::nil(),
            "item_ids": [],
        }))
        .expect("legacy cleared screen");
        assert_eq!(
            cleared,
            Screen::Cleared {
                list_id: Uuid::nil(),
                item_ids: Vec::new(),
                from_lists: false,
            }
        );

        let action: Action = serde_json::from_value(json!({
            "a": "clear_do",
            "list_id": Uuid::nil(),
        }))
        .expect("legacy clear action");
        assert_eq!(
            action,
            Action::ClearDo {
                list_id: Uuid::nil(),
                from_lists: false,
            }
        );
    }

    #[test]
    fn deleted_screen_ignores_the_legacy_shopping_field() {
        let with_legacy: Screen = serde_json::from_value(json!({
            "t": "deleted",
            "item_id": Uuid::nil(),
            "title": "Молоко",
            "shopping": true,
            "back": {"t": "menu"},
        }))
        .expect("legacy deleted screen");
        let current: Screen = serde_json::from_value(json!({
            "t": "deleted",
            "item_id": Uuid::nil(),
            "title": "Молоко",
            "back": {"t": "menu"},
        }))
        .expect("deleted screen");
        assert_eq!(with_legacy, current);
    }

    #[test]
    fn every_deep_screen_has_a_parent_for_each_level() {
        let list = Screen::List {
            list_id: Uuid::nil(),
            page: 0,
            edit: false,
            from_lists: false,
        };
        let screens = vec![
            Screen::Item {
                item_id: Uuid::nil(),
                back: Box::new(list.clone()),
                completion_id: None,
            },
            Screen::Due {
                item_id: Uuid::nil(),
                back: Box::new(list.clone()),
            },
            Screen::Deleted {
                item_id: Uuid::nil(),
                title: "Задача".into(),
                back: Box::new(list.clone()),
            },
            Screen::ConfirmDelete {
                item_id: Uuid::nil(),
                back: Box::new(list),
            },
            Screen::ConfirmClear {
                list_id: Uuid::nil(),
                from_lists: false,
            },
            Screen::Cleared {
                list_id: Uuid::nil(),
                item_ids: Vec::new(),
                from_lists: false,
            },
            Screen::Notifications,
            Screen::ReminderSettings,
            Screen::ReminderOffsets {
                target: ReminderOffsetTarget::Tasks,
            },
            Screen::ReminderOffsets {
                target: ReminderOffsetTarget::Events,
            },
            Screen::OverdueSettings,
            Screen::DigestSettings,
            Screen::DigestViewPicker { page: 0 },
            Screen::QuietSettings,
            Screen::LeadTime,
            Screen::Profile,
            Screen::Danger,
            Screen::Timezones,
            Screen::Family,
            Screen::Integrations { page: 0 },
            Screen::Invites,
            Screen::Journal { page: 0 },
            Screen::Member {
                user_id: Uuid::nil(),
            },
            Screen::ConfirmRemove {
                user_id: Uuid::nil(),
            },
            Screen::ConfirmTransfer {
                user_id: Uuid::nil(),
            },
            Screen::ConfirmRevokeToken {
                token_id: Uuid::nil(),
            },
            Screen::ConfirmLeave,
            Screen::InviteCreated {
                invite_id: Uuid::nil(),
                code: String::new(),
            },
            Screen::BuiltInView {
                preset: BuiltInPreset::Overdue,
                page: 0,
            },
            Screen::SavedView {
                view_id: Uuid::nil(),
                page: 0,
            },
            Screen::ConfirmDeleteView {
                view_id: Uuid::nil(),
            },
        ];

        for screen in screens {
            assert!(screen.depth() > 2, "{screen:?}");
            assert_eq!(
                screen.depth(),
                screen.parents().len() + 2,
                "each deep level needs a parent: {screen:?}"
            );
        }
    }

    #[test]
    fn old_onboarding_and_lead_forms_deserialize_with_defaults() {
        let form: Form = serde_json::from_value(json!({"form": "lead"})).expect("legacy lead form");
        assert_eq!(
            form,
            Form::Lead {
                target: ReminderOffsetTarget::Tasks
            }
        );

        let lead_start: Action =
            serde_json::from_value(json!({"a": "lead_start"})).expect("legacy lead_start action");
        assert_eq!(
            lead_start,
            Action::LeadStart {
                target: ReminderOffsetTarget::Tasks
            }
        );

        let toggle: Action =
            serde_json::from_value(json!({"a": "toggle", "setting": "quiet_hours"}))
                .expect("legacy toggle action");
        assert_eq!(
            toggle,
            Action::Toggle {
                setting: Setting::QuietHours,
                back: None,
            }
        );
    }

    #[test]
    fn notification_subscreens_have_expected_depth_and_parents() {
        assert_eq!(Screen::ReminderSettings.depth(), 4);
        assert_eq!(
            Screen::ReminderSettings.parents(),
            vec!["Настройки", "Уведомления"]
        );
        assert_eq!(Screen::DigestSettings.depth(), 4);
        assert_eq!(
            Screen::DigestSettings.parents(),
            vec!["Настройки", "Уведомления"]
        );
        assert_eq!(Screen::QuietSettings.depth(), 4);
        assert_eq!(
            Screen::QuietSettings.parents(),
            vec!["Настройки", "Уведомления"]
        );

        let tasks_offsets = Screen::ReminderOffsets {
            target: ReminderOffsetTarget::Tasks,
        };
        assert_eq!(tasks_offsets.depth(), 5);
        assert_eq!(
            tasks_offsets.parents(),
            vec!["Настройки", "Уведомления", "Напоминания"]
        );
        assert_eq!(Screen::OverdueSettings.depth(), 5);
        assert_eq!(
            Screen::OverdueSettings.parents(),
            vec!["Настройки", "Уведомления", "Напоминания"]
        );
        let picker = Screen::DigestViewPicker { page: 0 };
        assert_eq!(picker.depth(), 5);
        assert_eq!(picker.parents(), vec!["Настройки", "Уведомления", "Сводки"]);
    }

    #[test]
    fn views_screens_depth_parents_and_trails() {
        let views = Screen::Views { page: 0 };
        assert_eq!(views.depth(), 2);
        assert!(views.parents().is_empty());
        assert_eq!(views.trail_with_names("Виды", None, None, None), "Виды");

        for (preset, expected_crumb) in [
            (BuiltInPreset::Overdue, "Просроченные"),
            (BuiltInPreset::UrgentHigh, "Срочные и важные"),
            (BuiltInPreset::Unassigned, "Общие"),
            (BuiltInPreset::NoDue, "Без срока"),
        ] {
            let built_in = Screen::BuiltInView { preset, page: 0 };
            assert_eq!(built_in.depth(), 3);
            assert_eq!(built_in.parents(), vec!["Виды"]);
            assert_eq!(
                built_in.trail_with_names(expected_crumb, None, None, None),
                format!("Виды › {expected_crumb}")
            );

            let card = Screen::Item {
                item_id: Uuid::nil(),
                back: Box::new(built_in),
                completion_id: None,
            };
            assert_eq!(card.depth(), 4);
            assert_eq!(card.parents(), vec!["Виды", expected_crumb]);
            assert_eq!(
                card.trail_with_names("Купить молоко", None, None, None),
                format!("Виды › {expected_crumb} › Купить молоко")
            );
        }

        let saved = Screen::SavedView {
            view_id: Uuid::nil(),
            page: 1,
        };
        assert_eq!(saved.depth(), 3);
        assert_eq!(saved.parents(), vec!["Виды"]);
        assert_eq!(
            saved.trail_with_names("Горящее", None, None, None),
            "Виды › Горящее"
        );

        let confirm_view = Screen::ConfirmDeleteView {
            view_id: Uuid::nil(),
        };
        assert_eq!(confirm_view.depth(), 4);
        assert_eq!(confirm_view.parents(), vec!["Виды", "Вид"]);
        assert_eq!(
            confirm_view.trail_with_names("Удалить?", Some("Горящее"), None, None),
            "Виды › Горящее › Удалить?"
        );

        let item = Screen::Item {
            item_id: Uuid::nil(),
            back: Box::new(saved.clone()),
            completion_id: None,
        };
        assert_eq!(item.depth(), 4);
        assert_eq!(item.parents(), vec!["Виды", "Вид"]);
        assert_eq!(
            item.trail_with_names("Сдать отчёт", Some("Горящее"), None, None),
            "Виды › Горящее › Сдать отчёт"
        );

        let due = Screen::Due {
            item_id: Uuid::nil(),
            back: Box::new(saved.clone()),
        };
        assert_eq!(due.depth(), 5);
        assert_eq!(due.parents(), vec!["Виды", "Вид", "Карточка"]);
        assert_eq!(
            due.trail_with_names("Срок", Some("Горящее"), Some("Сдать отчёт"), None),
            "Виды › Горящее › Сдать отчёт › Срок"
        );

        let editor = Screen::Editor {
            item_id: Some(Uuid::nil()),
            back: Box::new(item),
        };
        assert_eq!(editor.depth(), 5);
        assert_eq!(editor.parents(), vec!["Виды", "Вид", "Карточка"]);
        assert_eq!(
            editor.trail_with_names("Сдать отчёт", Some("Горящее"), None, None),
            "Виды › Горящее › Карточка › Сдать отчёт"
        );

        let confirm_delete = Screen::ConfirmDelete {
            item_id: Uuid::nil(),
            back: Box::new(saved.clone()),
        };
        assert_eq!(confirm_delete.depth(), 4);
        assert_eq!(confirm_delete.parents(), vec!["Виды", "Вид"]);
        assert_eq!(
            confirm_delete.trail_with_names("Удалить?", Some("Горящее"), None, None),
            "Виды › Горящее › Удалить?"
        );

        let deleted = Screen::Deleted {
            item_id: Uuid::nil(),
            title: "Сдать отчёт".to_owned(),
            back: Box::new(saved),
        };
        assert_eq!(deleted.depth(), 4);
        assert_eq!(deleted.parents(), vec!["Виды", "Вид"]);
        assert_eq!(
            deleted.trail_with_names("Удалено", Some("Горящее"), None, None),
            "Виды › Горящее › Удалено"
        );
    }

    #[test]
    fn legacy_results_json_without_filter_deserializes_and_syncs() {
        let screen: Screen = serde_json::from_value(json!({
            "t": "results",
            "query": "молоко",
            "status": "done",
            "page": 2,
        }))
        .expect("legacy results screen");
        assert_eq!(
            screen,
            Screen::Results {
                query: "молоко".to_owned(),
                status: StatusFilter::Done,
                page: 2,
                filter: None,
            }
        );

        let serialized = serde_json::to_value(&screen).expect("serialize results");
        assert!(serialized.get("filter").is_none());

        let base = FilterSpec {
            tags: vec!["дом".to_owned()],
            priorities: vec![ItemPriority::Urgent],
            ..FilterSpec::default()
        };
        let synced = results_filter("  хлеб  ", StatusFilter::All, Some(&base));
        assert_eq!(synced.q.as_deref(), Some("хлеб"));
        assert_eq!(synced.status, StatusQuery::All);
        assert_eq!(synced.tags, vec!["дом".to_owned()]);
        assert_eq!(synced.priorities, vec![ItemPriority::Urgent]);

        let cleared_q = results_filter("   ", StatusFilter::Open, Some(&synced));
        assert_eq!(cleared_q.q, None);
        assert_eq!(cleared_q.status, StatusQuery::Open);
        assert_eq!(cleared_q.tags, vec!["дом".to_owned()]);
    }

    #[test]
    fn filter_step_expects_text_only_for_query_and_save_name() {
        assert!(FilterStep::Query.expects_text());
        assert!(FilterStep::SaveName.expects_text());
        for step in [
            FilterStep::Hub,
            FilterStep::Status,
            FilterStep::ListKind,
            FilterStep::List,
            FilterStep::Assignee,
            FilterStep::Priority,
            FilterStep::Tags,
            FilterStep::Due,
            FilterStep::Sort,
            FilterStep::SaveScope,
        ] {
            assert!(!step.expects_text(), "{step:?}");
        }
    }

    #[test]
    fn views_and_filter_types_round_trip_through_json() {
        let user_id = Uuid::now_v7();
        let view_id = Uuid::now_v7();
        let list_id = Uuid::now_v7();

        let spec = FilterSpec {
            q: Some("молоко".to_owned()),
            status: StatusQuery::All,
            list_kind: Some(ListKind::Tasks),
            list_id: Some(list_id),
            assignee: AssigneeFilter::User(user_id),
            priorities: vec![ItemPriority::Urgent, ItemPriority::High],
            tags: vec!["дом".to_owned()],
            due: Some(DuePreset::Next7Days),
            due_from: None,
            due_to: None,
            sort: SearchSort::PriorityDesc,
        };

        let results = Screen::Results {
            query: "молоко".to_owned(),
            status: StatusFilter::All,
            page: 2,
            filter: Some(Box::new(spec.clone())),
        };
        let results_rt: Screen =
            serde_json::from_value(serde_json::to_value(&results).expect("serialize results"))
                .expect("deserialize results");
        assert_eq!(results_rt, results);

        let form = Form::FilterBuilder(Box::new(FilterBuilder {
            spec: spec.clone(),
            step: FilterStep::SaveName,
            back: results.clone(),
            editing_view_id: Some(view_id),
            save_scope: Some(SavedViewScope::Household),
            tags_page: 1,
            lists_page: 2,
            error: Some("ошибка".to_owned()),
            filter_dirty: true,
        }));
        let form_rt: Form =
            serde_json::from_value(serde_json::to_value(&form).expect("serialize form"))
                .expect("deserialize form");
        assert_eq!(form_rt, form);

        let filter_open = Action::FilterOpen {
            filter: Box::new(spec),
            back: Screen::Views { page: 1 },
            editing_view_id: Some(view_id),
            start_save: true,
        };
        let filter_open_rt: Action = serde_json::from_value(
            serde_json::to_value(&filter_open).expect("serialize filter_open"),
        )
        .expect("deserialize filter_open");
        assert_eq!(filter_open_rt, filter_open);

        let filter_act = Action::Filter {
            act: FilterAct::SetAssignee(AssigneeFilter::User(user_id)),
        };
        let filter_act_rt: Action = serde_json::from_value(
            serde_json::to_value(&filter_act).expect("serialize filter_act"),
        )
        .expect("deserialize filter_act");
        assert_eq!(filter_act_rt, filter_act);

        let delete_do = Action::ViewDeleteDo { view_id };
        let delete_do_rt: Action = serde_json::from_value(
            serde_json::to_value(&delete_do).expect("serialize view_delete_do"),
        )
        .expect("deserialize view_delete_do");
        assert_eq!(delete_do_rt, delete_do);
    }

    #[test]
    fn bulk_form_and_actions_round_trip_through_json() {
        let item_id = Uuid::now_v7();
        let list_id = Uuid::now_v7();
        let view_id = Uuid::now_v7();
        let user_id = Uuid::now_v7();
        let bulk_op_id = Uuid::now_v7();

        let spec = FilterSpec {
            q: Some("отчёт".to_owned()),
            status: StatusQuery::Open,
            ..FilterSpec::default()
        };

        let sources = [
            BulkSource::BuiltIn(BuiltInPreset::Overdue),
            BulkSource::SavedView(view_id),
            BulkSource::Filter(Box::new(spec)),
            BulkSource::TaskList(list_id),
            BulkSource::Mine,
        ];
        let steps = [
            BulkStep::Selecting,
            BulkStep::PickDue,
            BulkStep::PickList,
            BulkStep::PickAssignee,
            BulkStep::ConfirmDelete,
        ];

        for (idx, source) in sources.iter().enumerate() {
            let step = steps[idx % steps.len()];
            let form = Form::BulkSelect(Box::new(BulkSelect {
                source: source.clone(),
                page: u32::try_from(idx).unwrap_or(0),
                selected: vec![item_id],
                step,
                back: Screen::Views { page: 0 },
            }));
            assert_eq!(form.kind_name(), "bulk_select");
            let encoded = serde_json::to_value(&form).expect("serialize Form::BulkSelect");
            let decoded: Form =
                serde_json::from_value(encoded).expect("deserialize Form::BulkSelect");
            assert_eq!(decoded, form);

            let start = Action::BulkStart {
                source: source.clone(),
                back: Screen::Mine { page: 1 },
            };
            assert_eq!(start.name(), "bulk_start");
            let start_rt: Action =
                serde_json::from_value(serde_json::to_value(&start).expect("serialize BulkStart"))
                    .expect("deserialize BulkStart");
            assert_eq!(start_rt, start);
        }

        let bulk_acts = [
            BulkAct::Toggle { item_id },
            BulkAct::Page { page: 2 },
            BulkAct::SelectPage,
            BulkAct::SelectAll,
            BulkAct::Clear,
            BulkAct::Step {
                step: BulkStep::Selecting,
            },
            BulkAct::Step {
                step: BulkStep::PickDue,
            },
            BulkAct::Step {
                step: BulkStep::PickList,
            },
            BulkAct::Step {
                step: BulkStep::PickAssignee,
            },
            BulkAct::Step {
                step: BulkStep::ConfirmDelete,
            },
            BulkAct::Due {
                preset: BulkDuePreset::Today,
            },
            BulkAct::Due {
                preset: BulkDuePreset::Tomorrow,
            },
            BulkAct::Due {
                preset: BulkDuePreset::NextWeek,
            },
            BulkAct::Due {
                preset: BulkDuePreset::Clear,
            },
            BulkAct::MoveList { list_id },
            BulkAct::Assign {
                assignee_user_id: Some(user_id),
            },
            BulkAct::Assign {
                assignee_user_id: None,
            },
            BulkAct::Complete,
            BulkAct::DeleteConfirm,
            BulkAct::Cancel,
        ];

        for act in bulk_acts {
            let action = Action::Bulk(act);
            assert_eq!(action.name(), "bulk");
            let encoded = serde_json::to_value(&action).expect("serialize Action::Bulk");
            let decoded: Action =
                serde_json::from_value(encoded).expect("deserialize Action::Bulk");
            assert_eq!(decoded, action);
        }

        let undo = Action::BulkUndo {
            bulk_operation_id: bulk_op_id,
            back: Screen::BuiltInView {
                preset: BuiltInPreset::Overdue,
                page: 0,
            },
        };
        assert_eq!(undo.name(), "bulk_undo");
        let undo_rt: Action =
            serde_json::from_value(serde_json::to_value(&undo).expect("serialize BulkUndo"))
                .expect("deserialize BulkUndo");
        assert_eq!(undo_rt, undo);
    }

    #[test]
    fn shopping_item_draft_category_id_json_roundtrip_and_legacy_snapshot() {
        assert_eq!(SHOPPING_PAGE_SIZE, 16);
        assert!(!Step::Category.expects_text());
        assert_eq!(
            EditorField::from_step(Step::Category),
            Some(EditorField::Category)
        );
        assert_eq!(EditorField::Category.step(), Step::Category);

        // Missing is omitted in JSON and deserializes back as Missing.
        let draft_missing = ItemDraft::default();
        assert_eq!(draft_missing.category_id, Field::Missing);
        let encoded_missing = serde_json::to_value(&draft_missing).expect("serialize missing");
        assert!(encoded_missing.get("category_id").is_none());
        let decoded_missing: ItemDraft =
            serde_json::from_value(encoded_missing).expect("deserialize missing");
        assert_eq!(decoded_missing.category_id, Field::Missing);

        // Null serializes as null and deserializes back as Null.
        let draft_null = ItemDraft {
            category_id: Field::Null,
            ..ItemDraft::default()
        };
        let encoded_null = serde_json::to_value(&draft_null).expect("serialize null");
        assert_eq!(encoded_null.get("category_id"), Some(&json!(null)));
        let decoded_null: ItemDraft =
            serde_json::from_value(encoded_null).expect("deserialize null");
        assert_eq!(decoded_null.category_id, Field::Null);

        // Value(uuid) serializes as "<uuid>" and deserializes back as Value(uuid).
        let cat_id = Uuid::now_v7();
        let draft_val = ItemDraft {
            category_id: Field::Value(cat_id),
            ..ItemDraft::default()
        };
        let encoded_val = serde_json::to_value(&draft_val).expect("serialize value");
        assert_eq!(encoded_val.get("category_id"), Some(&json!(cat_id)));
        let decoded_val: ItemDraft = serde_json::from_value(encoded_val).expect("deserialize val");
        assert_eq!(decoded_val.category_id, Field::Value(cat_id));

        // to_new_item passes category_id only for ListKind::Shopping.
        let list_id = Uuid::now_v7();
        let tz = chrono_tz::Europe::Moscow;
        let shopping_new = draft_val
            .to_new_item(list_id, tz, ListKind::Shopping)
            .expect("shopping new item");
        assert_eq!(shopping_new.category_id, Field::Value(cat_id));
        for other_kind in [ListKind::Checklist, ListKind::Tasks, ListKind::Events] {
            let other_new = draft_val
                .to_new_item(list_id, tz, other_kind)
                .expect("other new item");
            assert_eq!(other_new.category_id, Field::Missing, "{other_kind:?}");
        }

        // Legacy ItemSnapshot without category_id deserializes cleanly with None,
        // and from_snapshot maps None -> Field::Null, Some(id) -> Field::Value(id).
        let legacy_snap: ItemSnapshot = serde_json::from_value(json!({
            "list_id": list_id,
            "title": "Молоко",
            "notes": null,
            "due_at": null,
            "due_date": null,
            "priority": "normal",
            "assignee": null,
            "tags": [],
            "subtasks": [],
            "recurrence": null,
            "quantity": 1.0,
            "unit": "л"
        }))
        .expect("legacy snapshot");
        assert_eq!(legacy_snap.category_id, None);
        assert_eq!(
            ItemDraft::from_snapshot(&legacy_snap, tz).category_id,
            Field::Null
        );

        let mut snap_with_cat = legacy_snap;
        snap_with_cat.category_id = Some(cat_id);
        assert_eq!(
            ItemDraft::from_snapshot(&snap_with_cat, tz).category_id,
            Field::Value(cat_id)
        );
    }

    #[test]
    fn shopping_screens_depth_parents_and_trails() {
        let list_id = Uuid::now_v7();
        let cat_id = Uuid::now_v7();
        let store_id = Uuid::now_v7();
        let item_id = Uuid::now_v7();

        // Entry from Settings
        let manage_settings = Screen::ShoppingManage {
            back: Box::new(Screen::Settings),
        };
        assert_eq!(manage_settings.depth(), 3);
        assert_eq!(manage_settings.parents(), vec!["Настройки"]);
        assert_eq!(
            manage_settings.trail("Магазины и отделы", None),
            "Настройки › Магазины и отделы"
        );

        let cats_settings = Screen::ShoppingCategories {
            page: 0,
            back: Box::new(manage_settings.clone()),
        };
        assert_eq!(cats_settings.depth(), 4);
        assert_eq!(
            cats_settings.parents(),
            vec!["Настройки", "Магазины и отделы"]
        );

        let cat_settings = Screen::ShoppingCategory {
            category_id: cat_id,
            back: Box::new(cats_settings.clone()),
        };
        assert_eq!(cat_settings.depth(), 5);
        assert_eq!(
            cat_settings.parents(),
            vec!["Настройки", "Магазины и отделы", "Отделы"]
        );

        // Entry from List (from_lists: true) -> ShoppingMode -> ShoppingManage -> ShoppingStores -> ShoppingStore -> ShoppingStoreOrder
        let mode_from_lists = Screen::ShoppingMode {
            list_id,
            from_lists: true,
        };
        assert_eq!(mode_from_lists.depth(), 4);
        assert_eq!(mode_from_lists.parents(), vec!["Все списки", "Список"]);
        assert_eq!(
            mode_from_lists.trail("Сортировка", Some("Покупки")),
            "Все списки › Покупки › Сортировка"
        );

        let mode_from_menu = Screen::ShoppingMode {
            list_id,
            from_lists: false,
        };
        assert_eq!(mode_from_menu.depth(), 3);
        assert_eq!(mode_from_menu.parents(), vec!["Список"]);

        let manage_from_mode = Screen::ShoppingManage {
            back: Box::new(mode_from_lists.clone()),
        };
        assert_eq!(manage_from_mode.depth(), 5);
        assert_eq!(
            manage_from_mode.parents(),
            vec!["Все списки", "Список", "Сортировка"]
        );

        let stores = Screen::ShoppingStores {
            page: 0,
            back: Box::new(manage_settings),
        };
        let store = Screen::ShoppingStore {
            store_id,
            back: Box::new(stores),
        };
        let store_order = Screen::ShoppingStoreOrder {
            store_id,
            selected_category_id: Some(cat_id),
            page: 0,
            back: Box::new(store.clone()),
        };
        assert_eq!(store_order.depth(), 6);
        assert_eq!(store_order.depth(), store_order.parents().len() + 2);

        // ItemCategory from card
        let list = Screen::List {
            list_id,
            page: 0,
            edit: true,
            from_lists: false,
        };
        let card = Screen::Item {
            item_id,
            back: Box::new(list),
            completion_id: None,
        };
        let item_cat = Screen::ItemCategory {
            item_id,
            page: 0,
            back: Box::new(card),
        };
        assert_eq!(item_cat.depth(), 4);
        assert_eq!(item_cat.parents(), vec!["Список", "Карточка"]);
        assert_eq!(
            item_cat.trail_with_names("Отдел", Some("Покупки"), Some("Молоко"), None),
            "Покупки › Молоко › Отдел"
        );
    }

    #[test]
    fn shopping_form_and_actions_round_trip_through_json() {
        let list_id = Uuid::now_v7();
        let cat_id = Uuid::now_v7();
        let store_id = Uuid::now_v7();
        let item_id = Uuid::now_v7();

        let form = Form::ShoppingText {
            target: ShoppingTextTarget::RenameCategory(cat_id),
            back: Screen::Settings,
        };
        assert_eq!(form.kind_name(), "shopping_text");
        let rt: Form =
            serde_json::from_value(serde_json::to_value(&form).expect("ser")).expect("de");
        assert_eq!(rt, form);

        let actions = [
            Action::ShoppingSetMode {
                list_id,
                from_lists: true,
                mode: crate::domain::shopping::ShoppingSortMode::Store(store_id),
            },
            Action::ShoppingTextStart {
                target: ShoppingTextTarget::NewStore,
                back: Screen::Settings,
            },
            Action::ShoppingCategoryMove {
                category_id: cat_id,
                up: true,
                back: Screen::Settings,
            },
            Action::ShoppingCategoryDelete {
                category_id: cat_id,
                back: Screen::Settings,
            },
            Action::ShoppingStoreDelete {
                store_id,
                back: Screen::Settings,
            },
            Action::ShoppingStoreOrderSelect {
                store_id,
                category_id: cat_id,
                page: 1,
                back: Screen::Settings,
            },
            Action::ShoppingStoreOrderMove {
                store_id,
                category_id: cat_id,
                up: false,
                page: 1,
                back: Screen::Settings,
            },
            Action::ItemSetCategory {
                item_id,
                version: 3,
                category_id: Some(cat_id),
                back: Screen::Menu,
            },
        ];
        for action in actions {
            let rt: Action =
                serde_json::from_value(serde_json::to_value(&action).expect("ser")).expect("de");
            assert_eq!(rt, action);
        }
    }

    #[test]
    fn reminder_step_snapshot_draft_and_choices_round_trip() {
        assert!(!Step::Reminder.expects_text());
        assert!(Step::RemindAtText.expects_text());
        assert_eq!(
            EditorField::from_step(Step::Reminder),
            Some(EditorField::Reminder)
        );
        assert_eq!(
            EditorField::from_step(Step::RemindAtText),
            Some(EditorField::Reminder)
        );
        assert_eq!(EditorField::Reminder.step(), Step::Reminder);

        for choice in [
            Choice::ReminderMode(ItemReminderMode::Default),
            Choice::ReminderMode(ItemReminderMode::Mute),
            Choice::ReminderMode(ItemReminderMode::Custom),
            Choice::ReminderOffsetToggle(60),
            Choice::RemindAtClear,
        ] {
            let action = Action::Form {
                act: FormAct::Choose(choice),
            };
            assert_eq!(action.name(), "form");
            let rt: Action =
                serde_json::from_value(serde_json::to_value(&action).expect("ser")).expect("de");
            assert_eq!(rt, action);
        }

        let list_id = Uuid::now_v7();
        let tz = chrono_tz::Europe::Moscow;
        let remind_at = chrono::DateTime::parse_from_rfc3339("2026-11-15T12:00:00Z")
            .expect("dt")
            .with_timezone(&Utc);

        // Legacy ItemSnapshot without reminder fields deserializes with defaults.
        let legacy_snap: ItemSnapshot = serde_json::from_value(json!({
            "list_id": list_id,
            "title": "Позвонить",
            "notes": null,
            "due_at": null,
            "due_date": null,
            "priority": "normal",
            "assignee": null,
            "tags": [],
            "subtasks": [],
            "recurrence": null,
            "quantity": null,
            "unit": null
        }))
        .expect("legacy snapshot");
        assert_eq!(legacy_snap.reminder_mode, ItemReminderMode::Default);
        assert_eq!(legacy_snap.reminder_offsets, None);
        assert_eq!(legacy_snap.remind_at, None);

        // Legacy ItemDraft without reminder fields deserializes with defaults.
        let legacy_draft: ItemDraft = serde_json::from_value(json!({
            "title": "Позвонить",
            "notes": null,
            "date": null,
            "time": null,
            "priority": "normal",
            "assignee": null,
            "tags": [],
            "subtasks": [],
            "recurrence": null,
            "quantity": null,
            "unit": null
        }))
        .expect("legacy draft");
        assert_eq!(legacy_draft.reminder_mode, ItemReminderMode::Default);
        assert!(legacy_draft.reminder_offsets.is_empty());
        assert_eq!(legacy_draft.remind_at, None);

        // to_new_item propagates reminders only for Tasks and Events.
        let custom_draft = ItemDraft {
            title: "Оплатить".into(),
            reminder_mode: ItemReminderMode::Custom,
            reminder_offsets: vec![60, 15],
            remind_at: Some(remind_at),
            ..ItemDraft::default()
        };
        for kind in [ListKind::Tasks, ListKind::Events] {
            let new_item = custom_draft.to_new_item(list_id, tz, kind).expect("new");
            assert_eq!(new_item.reminder_mode, Some(ItemReminderMode::Custom));
            assert_eq!(new_item.reminder_offsets, Some(vec![60, 15]));
            assert_eq!(new_item.remind_at, Some(remind_at));
        }
        for kind in [ListKind::Shopping, ListKind::Checklist] {
            let new_item = custom_draft.to_new_item(list_id, tz, kind).expect("new");
            assert_eq!(new_item.reminder_mode, None);
            assert_eq!(new_item.reminder_offsets, None);
            assert_eq!(new_item.remind_at, None);
        }

        // patch_for(Step::Reminder) builds valid patches for Mute, Default, Custom.
        let mute_patch = ItemDraft {
            reminder_mode: ItemReminderMode::Mute,
            ..ItemDraft::default()
        }
        .patch_for(Step::Reminder, tz)
        .expect("mute patch");
        assert_eq!(
            mute_patch.reminder_mode,
            Field::Value(ItemReminderMode::Mute)
        );
        assert_eq!(mute_patch.reminder_offsets, Field::Missing);
        assert_eq!(mute_patch.remind_at, Field::Missing);

        let default_clear_patch = ItemDraft {
            reminder_mode: ItemReminderMode::Default,
            remind_at: None,
            ..ItemDraft::default()
        }
        .patch_for(Step::Reminder, tz)
        .expect("default patch");
        assert_eq!(
            default_clear_patch.reminder_mode,
            Field::Value(ItemReminderMode::Default)
        );
        assert_eq!(default_clear_patch.reminder_offsets, Field::Missing);
        assert_eq!(default_clear_patch.remind_at, Field::Null);

        let custom_patch = custom_draft
            .patch_for(Step::Reminder, tz)
            .expect("custom patch");
        assert_eq!(
            custom_patch.reminder_mode,
            Field::Value(ItemReminderMode::Custom)
        );
        assert_eq!(custom_patch.reminder_offsets, Field::Value(vec![60, 15]));
        assert_eq!(custom_patch.remind_at, Field::Value(remind_at));
    }
}
