//! Маршрутизация свободного текста по активному экрану.
//!
//! Одна таблица задаёт и путь текста, и подсказку ввода: подсказка строится из
//! [`TextRoute`], поэтому поведение и обещание экрана не расходятся.

use crate::domain::error::DomainError;
use crate::domain::models::{List, ListKind};
use crate::storage::repositories::lists;
use crate::telegram::ru;
use crate::telegram::views::{self, Lookup};

use super::model::{FilterStep, Form, Screen};
use super::{Ctx, Fail};

/// Куда уходит свободный текст на активном экране.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextRoute {
    /// Главное меню: общий разбор, подсказка меню.
    Menu,
    /// Открытое поле редактора, которое ждёт значение.
    EditorField,
    /// Редактор открыт, но текст сейчас не принимает.
    EditorBlocked,
    /// Поиск или результаты поиска: текст — новый запрос.
    Search,
    /// Шаг ввода поискового запроса `q` в конструкторе фильтров.
    FilterQuery,
    /// Шаг ввода названия вида в конструкторе фильтров.
    FilterSaveName,
    /// Конструктор фильтров открыт на шаге, который не ждёт текст.
    FilterBlocked,
    /// Режим массового выбора открыт и не принимает свободный текст.
    BulkBlocked,
    /// Форма ввода названия отдела или магазина покупок.
    ShoppingTextField,
    /// Экран настройки порядка отделов магазина: свободный текст заблокирован.
    ShoppingBlocked,
    /// Список покупок или чек-лист.
    ///
    /// Покупки (`direct: true`) добавляются сразу в этот список, с ним же
    /// уходит разбор. Чек-лист (`direct: false`) уходит в общий разбор без
    /// целевого списка, поэтому его подсказка — как у остальных общих экранов.
    ShoppingList {
        /// Список покупок, в который будут добавлены позиции.
        list_id: uuid::Uuid,
        /// Название списка для подсказки покупок.
        list_name: String,
        /// Прямое добавление в список покупок; у чек-листа — `false`.
        direct: bool,
    },
    /// Список задач: разбор с этим списком по умолчанию.
    TaskList {
        /// Список, выбранный по умолчанию.
        list_id: uuid::Uuid,
        /// Название списка для подсказки.
        list_name: String,
    },
    /// Остальные экраны: общий разбор.
    General,
}

impl TextRoute {
    /// Путь текста по экрану, активной форме и списку экрана.
    pub fn classify(screen: &Screen, form: Option<&Form>, list: Option<&List>) -> Self {
        let editor = match form {
            Some(Form::Editor(editor)) => Some(editor),
            _ => None,
        };
        match screen {
            Screen::Menu => Self::Menu,
            Screen::Editor { .. } => match editor.and_then(|editor| editor.field) {
                Some(step) if step.expects_text() => Self::EditorField,
                _ => Self::EditorBlocked,
            },
            Screen::Form => match form {
                Some(Form::Search) => Self::Search,
                Some(Form::Editor(editor)) => match editor.field {
                    Some(step) if step.expects_text() => Self::EditorField,
                    _ => Self::EditorBlocked,
                },
                Some(Form::FilterBuilder(builder)) => match builder.step {
                    FilterStep::Query => Self::FilterQuery,
                    FilterStep::SaveName => Self::FilterSaveName,
                    _ => Self::FilterBlocked,
                },
                Some(Form::BulkSelect(_)) => Self::BulkBlocked,
                Some(Form::ShoppingText { .. }) => Self::ShoppingTextField,
                _ => Self::General,
            },
            Screen::Results { .. } => Self::Search,
            Screen::List { .. } => match list {
                Some(list) if list.kind == ListKind::Tasks => Self::TaskList {
                    list_id: list.id,
                    list_name: list.name.clone(),
                },
                Some(list) => Self::ShoppingList {
                    list_id: list.id,
                    list_name: list.name.clone(),
                    direct: list.kind == ListKind::Shopping,
                },
                None => Self::General,
            },
            Screen::Agenda { .. } => Self::Menu,
            Screen::ShoppingStoreOrder { .. } => Self::ShoppingBlocked,
            Screen::Welcome
            | Screen::FirstContact(_)
            | Screen::Lists
            | Screen::Item { .. }
            | Screen::Due { .. }
            | Screen::Deleted { .. }
            | Screen::ConfirmDelete { .. }
            | Screen::ConfirmClear { .. }
            | Screen::Cleared { .. }
            | Screen::ConfirmRemove { .. }
            | Screen::ConfirmTransfer { .. }
            | Screen::ConfirmRevokeToken { .. }
            | Screen::ConfirmLeave
            | Screen::InviteCreated { .. }
            | Screen::Mine { .. }
            | Screen::History { .. }
            | Screen::Views { .. }
            | Screen::BuiltInView { .. }
            | Screen::SavedView { .. }
            | Screen::ConfirmDeleteView { .. }
            | Screen::Settings
            | Screen::Profile
            | Screen::Danger
            | Screen::Notifications
            | Screen::ReminderSettings
            | Screen::ReminderOffsets { .. }
            | Screen::OverdueSettings
            | Screen::DigestSettings
            | Screen::DigestViewPicker { .. }
            | Screen::QuietSettings
            | Screen::LeadTime
            | Screen::Timezones
            | Screen::Family
            | Screen::Integrations { .. }
            | Screen::Member { .. }
            | Screen::Invites
            | Screen::Journal { .. }
            | Screen::ShoppingMode { .. }
            | Screen::ShoppingManage { .. }
            | Screen::ShoppingCategories { .. }
            | Screen::ShoppingCategory { .. }
            | Screen::ConfirmDeleteCategory { .. }
            | Screen::ShoppingStores { .. }
            | Screen::ShoppingStore { .. }
            | Screen::ConfirmDeleteStore { .. }
            | Screen::ItemCategory { .. }
            | Screen::Processing { .. }
            | Screen::Draft { .. } => Self::General,
        }
    }

    /// Подсказка ввода, которую показывает этот путь. `None` — экран уже
    /// объясняет ввод сам (поле редактора) или текст здесь ничего не делает.
    pub fn hint(&self, llm_capture: bool) -> Option<String> {
        match self {
            Self::Menu => Some(
                if llm_capture {
                    ru::MENU_HINT
                } else {
                    ru::MENU_HINT_NO_LLM
                }
                .to_owned(),
            ),
            Self::Search => Some(ru::SEARCH_HINT.to_owned()),
            Self::FilterQuery => Some(ru::FILTER_QUERY_HINT.to_owned()),
            Self::FilterSaveName => Some(ru::FILTER_SAVE_NAME_HINT.to_owned()),
            Self::ShoppingList {
                list_name,
                direct: true,
                ..
            } if !llm_capture => Some(ru::split_list_hint(list_name)),
            Self::ShoppingList {
                list_name,
                direct: true,
                ..
            }
            | Self::TaskList { list_name, .. } => Some(ru::list_hint(list_name)),
            // Чек-лист уходит в общий разбор: подсказка та же, что в меню, и
            // не называет список, чтобы не обещать целевой список.
            Self::ShoppingList { direct: false, .. } => Some(
                if llm_capture {
                    ru::MENU_HINT
                } else {
                    ru::MENU_HINT_NO_LLM
                }
                .to_owned(),
            ),
            Self::EditorField
            | Self::EditorBlocked
            | Self::FilterBlocked
            | Self::BulkBlocked
            | Self::ShoppingTextField
            | Self::ShoppingBlocked
            | Self::General => None,
        }
    }
}

/// Путь текста для активного экрана чата.
pub async fn route(ctx: &mut Ctx<'_>, screen: &Screen) -> Result<TextRoute, Fail> {
    let form = match screen {
        Screen::Editor { .. } | Screen::Form => active_form(ctx).await?,
        _ => None,
    };
    let list = match screen {
        Screen::List { list_id, .. } => {
            let household_id = ctx.household()?.id;
            match lists::get_visible(&mut *ctx.conn, household_id, *list_id).await {
                Ok(list) => Some(list),
                Err(DomainError::NotFound) => None,
                Err(error) => return Err(error.into()),
            }
        }
        _ => None,
    };
    Ok(TextRoute::classify(screen, form.as_ref(), list.as_ref()))
}

async fn active_form(ctx: &mut Ctx<'_>) -> Result<Option<Form>, Fail> {
    match views::conversation(&mut *ctx.conn, ctx.chat_id, ctx.now).await? {
        Lookup::Active(conversation) if conversation.telegram_user_id == ctx.sender.id => {
            Ok(super::forms::parse(conversation.data))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use chrono::Utc;
    use uuid::Uuid;

    use super::*;
    use crate::domain::models::{List, ListKind};
    use crate::domain::search::{BuiltInPreset, FilterSpec};
    use crate::telegram::bot::model::{
        BulkSelect, BulkSource, BulkStep, Editor, EditorTarget, FilterBuilder, FilterStep,
        FirstContactScreen, ItemDraft, StatusFilter, Step,
    };

    fn bulk_select(step: BulkStep) -> Form {
        Form::BulkSelect(Box::new(BulkSelect {
            source: BulkSource::Mine,
            page: 0,
            selected: Vec::new(),
            step,
            back: Screen::Mine { page: 0 },
        }))
    }

    fn filter_builder(step: FilterStep) -> Form {
        Form::FilterBuilder(Box::new(FilterBuilder {
            spec: FilterSpec::default(),
            step,
            back: Screen::Menu,
            editing_view_id: None,
            save_scope: None,
            tags_page: 0,
            lists_page: 0,
            error: None,
            filter_dirty: false,
        }))
    }

    fn editor(field: Option<Step>) -> Editor {
        Editor {
            target: EditorTarget::New {
                kind: ListKind::Tasks,
                back: Screen::Menu,
            },
            draft: ItemDraft::default(),
            touched: BTreeSet::new(),
            field,
            field_back: None,
            field_backup: None,
            list_id: Uuid::nil(),
            error: None,
            conflict: None,
            conflict_seen: None,
            duplicate: None,
            category_page: 0,
        }
    }

    fn list(kind: ListKind, name: &str) -> List {
        List {
            id: Uuid::new_v4(),
            household_id: Uuid::nil(),
            kind,
            name: name.to_owned(),
            is_default: false,
            is_archived: false,
            position: 0,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            deleted_at: None,
        }
    }

    fn screens() -> Vec<(Screen, Option<Form>, Option<List>)> {
        let tasks = list(ListKind::Tasks, "Дача");
        let shopping = list(ListKind::Shopping, "Покупки");
        let checklist = list(ListKind::Checklist, "Сборы");
        let events = list(ListKind::Events, "Календарь");
        let back = Box::new(Screen::Menu);
        vec![
            (Screen::Menu, None, None),
            (Screen::Welcome, None, None),
            (
                Screen::FirstContact(FirstContactScreen::AskInvite),
                None,
                None,
            ),
            (Screen::Lists, None, None),
            (
                Screen::Agenda {
                    list: None,
                    page: 0,
                },
                None,
                None,
            ),
            (
                Screen::List {
                    list_id: tasks.id,
                    page: 0,
                    edit: false,
                    from_lists: false,
                },
                None,
                Some(tasks),
            ),
            (
                Screen::List {
                    list_id: shopping.id,
                    page: 0,
                    edit: false,
                    from_lists: false,
                },
                None,
                Some(shopping),
            ),
            (
                Screen::List {
                    list_id: checklist.id,
                    page: 0,
                    edit: false,
                    from_lists: false,
                },
                None,
                Some(checklist),
            ),
            (
                Screen::List {
                    list_id: events.id,
                    page: 0,
                    edit: false,
                    from_lists: false,
                },
                None,
                Some(events),
            ),
            (
                Screen::List {
                    list_id: Uuid::nil(),
                    page: 0,
                    edit: false,
                    from_lists: false,
                },
                None,
                None,
            ),
            (
                Screen::Item {
                    item_id: Uuid::nil(),
                    back: back.clone(),
                    completion_id: None,
                },
                None,
                None,
            ),
            (
                Screen::Due {
                    item_id: Uuid::nil(),
                    back: back.clone(),
                },
                None,
                None,
            ),
            (
                Screen::Editor {
                    item_id: None,
                    back: back.clone(),
                },
                None,
                None,
            ),
            (
                Screen::Editor {
                    item_id: None,
                    back: back.clone(),
                },
                Some(Form::Editor(editor(Some(Step::Title)))),
                None,
            ),
            (
                Screen::Editor {
                    item_id: None,
                    back: back.clone(),
                },
                Some(Form::Editor(editor(Some(Step::Due)))),
                None,
            ),
            (
                Screen::Deleted {
                    item_id: Uuid::nil(),
                    title: String::new(),
                    back: back.clone(),
                },
                None,
                None,
            ),
            (
                Screen::ConfirmDelete {
                    item_id: Uuid::nil(),
                    back: back.clone(),
                },
                None,
                None,
            ),
            (
                Screen::ConfirmClear {
                    list_id: Uuid::nil(),
                    from_lists: false,
                },
                None,
                None,
            ),
            (
                Screen::Cleared {
                    list_id: Uuid::nil(),
                    item_ids: Vec::new(),
                    from_lists: false,
                },
                None,
                None,
            ),
            (
                Screen::ConfirmRemove {
                    user_id: Uuid::nil(),
                },
                None,
                None,
            ),
            (
                Screen::ConfirmTransfer {
                    user_id: Uuid::nil(),
                },
                None,
                None,
            ),
            (
                Screen::ConfirmRevokeToken {
                    token_id: Uuid::nil(),
                },
                None,
                None,
            ),
            (Screen::ConfirmLeave, None, None),
            (
                Screen::InviteCreated {
                    invite_id: Uuid::nil(),
                    code: String::new(),
                },
                None,
                None,
            ),
            (Screen::Mine { page: 0 }, None, None),
            (
                Screen::History {
                    page: 0,
                    back: Box::new(Screen::Menu),
                },
                None,
                None,
            ),
            (
                Screen::Results {
                    query: String::new(),
                    status: StatusFilter::Open,
                    page: 0,
                    filter: None,
                },
                None,
                None,
            ),
            (
                Screen::Results {
                    query: String::new(),
                    status: StatusFilter::Open,
                    page: 0,
                    filter: Some(Box::new(FilterSpec {
                        tags: vec!["дом".to_owned()],
                        ..FilterSpec::default()
                    })),
                },
                None,
                None,
            ),
            (Screen::Views { page: 0 }, None, None),
            (
                Screen::BuiltInView {
                    preset: BuiltInPreset::Overdue,
                    page: 0,
                },
                None,
                None,
            ),
            (
                Screen::SavedView {
                    view_id: Uuid::nil(),
                    page: 0,
                },
                None,
                None,
            ),
            (
                Screen::ConfirmDeleteView {
                    view_id: Uuid::nil(),
                },
                None,
                None,
            ),
            (Screen::Settings, None, None),
            (Screen::Profile, None, None),
            (Screen::Danger, None, None),
            (Screen::Notifications, None, None),
            (Screen::ReminderSettings, None, None),
            (
                Screen::ReminderOffsets {
                    target: crate::telegram::bot::model::ReminderOffsetTarget::Tasks,
                },
                None,
                None,
            ),
            (
                Screen::ReminderOffsets {
                    target: crate::telegram::bot::model::ReminderOffsetTarget::Events,
                },
                None,
                None,
            ),
            (Screen::OverdueSettings, None, None),
            (Screen::DigestSettings, None, None),
            (Screen::DigestViewPicker { page: 0 }, None, None),
            (Screen::QuietSettings, None, None),
            (Screen::LeadTime, None, None),
            (Screen::Timezones, None, None),
            (Screen::Family, None, None),
            (Screen::Integrations { page: 0 }, None, None),
            (
                Screen::Member {
                    user_id: Uuid::nil(),
                },
                None,
                None,
            ),
            (Screen::Invites, None, None),
            (Screen::Journal { page: 0 }, None, None),
            (Screen::Form, None, None),
            (Screen::Form, Some(Form::Search), None),
            (
                Screen::Form,
                Some(Form::Onboarding {
                    name: None,
                    claim_id: None,
                }),
                None,
            ),
            (Screen::Form, Some(Form::Editor(editor(None))), None),
            (Screen::Form, Some(filter_builder(FilterStep::Query)), None),
            (
                Screen::Form,
                Some(filter_builder(FilterStep::SaveName)),
                None,
            ),
            (Screen::Form, Some(filter_builder(FilterStep::Hub)), None),
            (Screen::Form, Some(filter_builder(FilterStep::Tags)), None),
            (
                Screen::Form,
                Some(filter_builder(FilterStep::SaveScope)),
                None,
            ),
            (Screen::Form, Some(bulk_select(BulkStep::Selecting)), None),
            (
                Screen::Form,
                Some(Form::ShoppingText {
                    target: crate::telegram::bot::model::ShoppingTextTarget::NewCategory,
                    back: Screen::Settings,
                }),
                None,
            ),
            (
                Screen::ShoppingMode {
                    list_id: Uuid::nil(),
                    from_lists: false,
                },
                None,
                None,
            ),
            (
                Screen::ShoppingManage {
                    back: Box::new(Screen::Settings),
                },
                None,
                None,
            ),
            (
                Screen::ShoppingCategories {
                    page: 0,
                    back: Box::new(Screen::Settings),
                },
                None,
                None,
            ),
            (
                Screen::ShoppingCategory {
                    category_id: Uuid::nil(),
                    back: Box::new(Screen::Settings),
                },
                None,
                None,
            ),
            (
                Screen::ConfirmDeleteCategory {
                    category_id: Uuid::nil(),
                    back: Box::new(Screen::Settings),
                },
                None,
                None,
            ),
            (
                Screen::ShoppingStores {
                    page: 0,
                    back: Box::new(Screen::Settings),
                },
                None,
                None,
            ),
            (
                Screen::ShoppingStore {
                    store_id: Uuid::nil(),
                    back: Box::new(Screen::Settings),
                },
                None,
                None,
            ),
            (
                Screen::ShoppingStoreOrder {
                    store_id: Uuid::nil(),
                    selected_category_id: None,
                    page: 0,
                    back: Box::new(Screen::Settings),
                },
                None,
                None,
            ),
            (
                Screen::ConfirmDeleteStore {
                    store_id: Uuid::nil(),
                    back: Box::new(Screen::Settings),
                },
                None,
                None,
            ),
            (
                Screen::ItemCategory {
                    item_id: Uuid::nil(),
                    page: 0,
                    back: Box::new(Screen::Menu),
                },
                None,
                None,
            ),
            (Screen::Processing { job_id: None }, None, None),
            (
                Screen::Draft {
                    draft_id: Uuid::nil(),
                },
                None,
                None,
            ),
        ]
    }

    #[test]
    fn every_screen_hint_matches_the_text_route() {
        for (screen, form, list) in screens() {
            let route = TextRoute::classify(&screen, form.as_ref(), list.as_ref());
            let expected = |llm_capture: bool| match &screen {
                // Повестка идёт тем же путём, что меню.
                Screen::Menu | Screen::Agenda { .. } => Some(
                    if llm_capture {
                        ru::MENU_HINT
                    } else {
                        ru::MENU_HINT_NO_LLM
                    }
                    .to_owned(),
                ),
                Screen::Results { .. } => Some(ru::SEARCH_HINT.to_owned()),
                Screen::List { .. } => list.as_ref().map(|list| match list.kind {
                    ListKind::Shopping if !llm_capture => ru::split_list_hint(&list.name),
                    ListKind::Shopping | ListKind::Tasks => ru::list_hint(&list.name),
                    // Чек-лист и список событий уходят в общий разбор, поэтому
                    // обещают то же, что остальные экраны с общим разбором.
                    ListKind::Checklist | ListKind::Events => if llm_capture {
                        ru::MENU_HINT
                    } else {
                        ru::MENU_HINT_NO_LLM
                    }
                    .to_owned(),
                }),
                Screen::Form => match form.as_ref() {
                    Some(Form::Search) => Some(ru::SEARCH_HINT.to_owned()),
                    Some(Form::FilterBuilder(builder)) => match builder.step {
                        FilterStep::Query => Some(ru::FILTER_QUERY_HINT.to_owned()),
                        FilterStep::SaveName => Some(ru::FILTER_SAVE_NAME_HINT.to_owned()),
                        _ => None,
                    },
                    _ => None,
                },
                Screen::Welcome
                | Screen::FirstContact(_)
                | Screen::Lists
                | Screen::Item { .. }
                | Screen::Due { .. }
                | Screen::Editor { .. }
                | Screen::Deleted { .. }
                | Screen::ConfirmDelete { .. }
                | Screen::ConfirmClear { .. }
                | Screen::Cleared { .. }
                | Screen::ConfirmRemove { .. }
                | Screen::ConfirmTransfer { .. }
                | Screen::ConfirmRevokeToken { .. }
                | Screen::ConfirmLeave
                | Screen::InviteCreated { .. }
                | Screen::Mine { .. }
                | Screen::History { .. }
                | Screen::Views { .. }
                | Screen::BuiltInView { .. }
                | Screen::SavedView { .. }
                | Screen::ConfirmDeleteView { .. }
                | Screen::Settings
                | Screen::Profile
                | Screen::Danger
                | Screen::Notifications
                | Screen::ReminderSettings
                | Screen::ReminderOffsets { .. }
                | Screen::OverdueSettings
                | Screen::DigestSettings
                | Screen::DigestViewPicker { .. }
                | Screen::QuietSettings
                | Screen::LeadTime
                | Screen::Timezones
                | Screen::Family
                | Screen::Integrations { .. }
                | Screen::Member { .. }
                | Screen::Invites
                | Screen::Journal { .. }
                | Screen::ShoppingMode { .. }
                | Screen::ShoppingManage { .. }
                | Screen::ShoppingCategories { .. }
                | Screen::ShoppingCategory { .. }
                | Screen::ConfirmDeleteCategory { .. }
                | Screen::ShoppingStores { .. }
                | Screen::ShoppingStore { .. }
                | Screen::ShoppingStoreOrder { .. }
                | Screen::ConfirmDeleteStore { .. }
                | Screen::ItemCategory { .. }
                | Screen::Processing { .. }
                | Screen::Draft { .. } => None,
            };
            for llm_capture in [true, false] {
                assert_eq!(
                    route.hint(llm_capture),
                    expected(llm_capture),
                    "hint and text path disagree for {screen:?}, llm_capture={llm_capture}"
                );
            }
        }
    }

    #[test]
    fn the_agenda_routes_text_like_the_menu() {
        let screen = Screen::Agenda {
            list: None,
            page: 0,
        };
        let route = TextRoute::classify(&screen, None, None);
        assert_eq!(route, TextRoute::Menu);
        for llm_capture in [true, false] {
            assert_eq!(route.hint(llm_capture), TextRoute::Menu.hint(llm_capture));
        }
    }

    #[test]
    fn a_tasks_list_routes_capture_with_its_own_id() {
        let tasks = list(ListKind::Tasks, "Дача");
        let screen = Screen::List {
            list_id: tasks.id,
            page: 0,
            edit: false,
            from_lists: false,
        };
        assert_eq!(
            TextRoute::classify(&screen, None, Some(&tasks)),
            TextRoute::TaskList {
                list_id: tasks.id,
                list_name: "Дача".to_owned(),
            }
        );
    }

    #[test]
    fn an_editor_between_fields_blocks_text() {
        let screen = Screen::Editor {
            item_id: None,
            back: Box::new(Screen::Menu),
        };
        let form = Form::Editor(editor(None));
        assert_eq!(
            TextRoute::classify(&screen, Some(&form), None),
            TextRoute::EditorBlocked
        );
    }

    #[test]
    fn a_checklist_list_is_not_direct_and_uses_the_general_hint() {
        let checklist = list(ListKind::Checklist, "Дача");
        let screen = Screen::List {
            list_id: checklist.id,
            page: 0,
            edit: false,
            from_lists: false,
        };
        let route = TextRoute::classify(&screen, None, Some(&checklist));
        assert_eq!(
            route,
            TextRoute::ShoppingList {
                list_id: checklist.id,
                list_name: "Дача".to_owned(),
                direct: false,
            }
        );
        assert_eq!(route.hint(true), Some(ru::MENU_HINT.to_owned()));
        assert_eq!(route.hint(false), Some(ru::MENU_HINT_NO_LLM.to_owned()));
        for llm_capture in [true, false] {
            let hint = route.hint(llm_capture).expect("checklist hint");
            assert!(
                !hint.contains("Дача"),
                "the checklist hint must not name the list: {hint}"
            );
        }
    }

    #[test]
    fn views_screens_route_to_general_without_hint() {
        let screens = [
            Screen::Views { page: 0 },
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
            let route = TextRoute::classify(&screen, None, None);
            assert_eq!(route, TextRoute::General);
            for llm_capture in [true, false] {
                assert_eq!(route.hint(llm_capture), None);
            }
        }
    }

    #[test]
    fn results_with_filter_routes_to_search() {
        let screen = Screen::Results {
            query: String::new(),
            status: StatusFilter::Open,
            page: 0,
            filter: Some(Box::new(FilterSpec {
                tags: vec!["дом".to_owned()],
                ..FilterSpec::default()
            })),
        };
        let route = TextRoute::classify(&screen, None, None);
        assert_eq!(route, TextRoute::Search);
        for llm_capture in [true, false] {
            assert_eq!(route.hint(llm_capture), Some(ru::SEARCH_HINT.to_owned()));
        }
    }

    #[test]
    fn filter_builder_routes_query_save_name_and_blocks_other_steps() {
        let query_form = filter_builder(FilterStep::Query);
        let query_route = TextRoute::classify(&Screen::Form, Some(&query_form), None);
        assert_eq!(query_route, TextRoute::FilterQuery);
        for llm_capture in [true, false] {
            assert_eq!(
                query_route.hint(llm_capture),
                Some(ru::FILTER_QUERY_HINT.to_owned())
            );
        }

        let name_form = filter_builder(FilterStep::SaveName);
        let name_route = TextRoute::classify(&Screen::Form, Some(&name_form), None);
        assert_eq!(name_route, TextRoute::FilterSaveName);
        for llm_capture in [true, false] {
            assert_eq!(
                name_route.hint(llm_capture),
                Some(ru::FILTER_SAVE_NAME_HINT.to_owned())
            );
        }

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
            let form = filter_builder(step);
            let route = TextRoute::classify(&Screen::Form, Some(&form), None);
            assert_eq!(route, TextRoute::FilterBlocked, "step={step:?}");
            for llm_capture in [true, false] {
                assert_eq!(route.hint(llm_capture), None);
            }
        }
    }

    #[test]
    fn bulk_select_blocks_text_on_all_steps() {
        for step in [
            BulkStep::Selecting,
            BulkStep::PickDue,
            BulkStep::PickList,
            BulkStep::PickAssignee,
            BulkStep::ConfirmDelete,
        ] {
            let form = bulk_select(step);
            let route = TextRoute::classify(&Screen::Form, Some(&form), None);
            assert_eq!(route, TextRoute::BulkBlocked, "step={step:?}");
            for llm_capture in [true, false] {
                assert_eq!(route.hint(llm_capture), None);
            }
        }
    }

    #[test]
    fn shopping_text_form_and_store_order_route_text_correctly() {
        use crate::telegram::bot::model::ShoppingTextTarget;

        let form = Form::ShoppingText {
            target: ShoppingTextTarget::NewCategory,
            back: Screen::Settings,
        };
        let route = TextRoute::classify(&Screen::Form, Some(&form), None);
        assert_eq!(route, TextRoute::ShoppingTextField);
        for llm_capture in [true, false] {
            assert_eq!(route.hint(llm_capture), None);
        }

        let order_screen = Screen::ShoppingStoreOrder {
            store_id: Uuid::nil(),
            selected_category_id: None,
            page: 0,
            back: Box::new(Screen::Settings),
        };
        let route = TextRoute::classify(&order_screen, None, None);
        assert_eq!(route, TextRoute::ShoppingBlocked);
        for llm_capture in [true, false] {
            assert_eq!(route.hint(llm_capture), None);
        }

        let general_screens = [
            Screen::ShoppingMode {
                list_id: Uuid::nil(),
                from_lists: false,
            },
            Screen::ShoppingManage {
                back: Box::new(Screen::Settings),
            },
            Screen::ShoppingCategories {
                page: 0,
                back: Box::new(Screen::Settings),
            },
            Screen::ShoppingCategory {
                category_id: Uuid::nil(),
                back: Box::new(Screen::Settings),
            },
            Screen::ConfirmDeleteCategory {
                category_id: Uuid::nil(),
                back: Box::new(Screen::Settings),
            },
            Screen::ShoppingStores {
                page: 0,
                back: Box::new(Screen::Settings),
            },
            Screen::ShoppingStore {
                store_id: Uuid::nil(),
                back: Box::new(Screen::Settings),
            },
            Screen::ConfirmDeleteStore {
                store_id: Uuid::nil(),
                back: Box::new(Screen::Settings),
            },
            Screen::ItemCategory {
                item_id: Uuid::nil(),
                page: 0,
                back: Box::new(Screen::Menu),
            },
        ];
        for screen in general_screens {
            let route = TextRoute::classify(&screen, None, None);
            assert_eq!(route, TextRoute::General, "{screen:?}");
            for llm_capture in [true, false] {
                assert_eq!(route.hint(llm_capture), None);
            }
        }
    }

    #[test]
    fn reminder_steps_route_text_only_for_remind_at_text() {
        let screen = Screen::Editor {
            item_id: None,
            back: Box::new(Screen::Menu),
        };
        assert_eq!(
            TextRoute::classify(
                &screen,
                Some(&Form::Editor(editor(Some(Step::Reminder)))),
                None
            ),
            TextRoute::EditorBlocked
        );
        assert_eq!(
            TextRoute::classify(
                &screen,
                Some(&Form::Editor(editor(Some(Step::RemindAtText)))),
                None
            ),
            TextRoute::EditorField
        );
    }
}
