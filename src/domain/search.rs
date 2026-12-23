//! Поиск: фильтры и курсорная пагинация.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::error::DomainError;
use super::events::start_of_day;
use super::models::{ItemPriority, ListKind};
use super::recurrence::resolve_local;
use super::validation::normalize_tags;

/// Размер страницы по умолчанию.
pub const DEFAULT_LIMIT: i64 = 20;
/// Максимальный размер страницы.
pub const MAX_LIMIT: i64 = 50;
/// Максимальная длина текстового поискового запроса `q`.
pub const MAX_QUERY: usize = 200;

/// Фильтр по статусу элемента в поисковом запросе.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusQuery {
    /// Только открытые элементы.
    #[default]
    Open,
    /// Только выполненные элементы.
    Done,
    /// Все элементы независимо от статуса.
    All,
}

/// Фильтр по исполнителю.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssigneeFilter {
    /// Любой исполнитель.
    #[default]
    Any,
    /// «Мои задачи»: назначенные текущему участнику и общие в списках `tasks`.
    Mine,
    /// Только общие элементы без исполнителя.
    Unassigned,
    /// Конкретный участник.
    User(Uuid),
}

/// Относительный пресет срока.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuePreset {
    /// Просроченные (без событий и вседневных на сегодня).
    Overdue,
    /// На сегодня (весь локальный календарный день).
    Today,
    /// На завтра.
    Tomorrow,
    /// На ближайшие 7 календарных дней (включая сегодня).
    #[serde(rename = "next_7_days")]
    Next7Days,
    /// Без срока.
    NoDue,
    /// С любым сроком.
    HasDue,
}

/// Режим сортировки результатов поиска.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSort {
    /// По умолчанию: релевантность (при непустом `q`), затем срок и `id`.
    #[default]
    Default,
    /// По сроку по возрастанию, затем приоритет по убыванию и `id`.
    DueAsc,
    /// По приоритету по убыванию, затем срок по возрастанию и `id`.
    PriorityDesc,
    /// По времени создания по убыванию, затем `id` по убыванию.
    CreatedDesc,
    /// По времени обновления по убыванию, затем `id` по убыванию.
    UpdatedDesc,
}

/// Единая спецификация фильтров и сортировки для поиска и сохранённых видов.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterSpec {
    /// Текст для поиска.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
    /// Статус.
    #[serde(default)]
    pub status: StatusQuery,
    /// Вид списка.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_kind: Option<ListKind>,
    /// Идентификатор списка.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_id: Option<Uuid>,
    /// Исполнитель.
    #[serde(default)]
    pub assignee: AssigneeFilter,
    /// Приоритеты (дедуплицируются с сохранением порядка).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub priorities: Vec<ItemPriority>,
    /// Теги (нормализуются через `validation::normalize_tags`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Относительный пресет срока.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<DuePreset>,
    /// Начало диапазона сроков (включающее).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_from: Option<DateTime<Utc>>,
    /// Конец диапазона сроков (исключающий).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_to: Option<DateTime<Utc>>,
    /// Режим сортировки.
    #[serde(default)]
    pub sort: SearchSort,
}

impl FilterSpec {
    /// Нормализовать и проверить спецификацию фильтра.
    pub fn normalize_and_validate(mut self) -> Result<Self, DomainError> {
        self.q = match self.q {
            Some(q) => {
                if q.contains('\0') {
                    return Err(DomainError::Validation(
                        "query must not contain NUL character".into(),
                    ));
                }
                let trimmed = q.trim();
                if trimmed.is_empty() {
                    None
                } else if trimmed.chars().count() > MAX_QUERY {
                    return Err(DomainError::Validation(format!(
                        "query must be at most {MAX_QUERY} characters"
                    )));
                } else {
                    Some(trimmed.to_owned())
                }
            }
            None => None,
        };

        self.tags = normalize_tags(self.tags)?;

        let mut priorities = Vec::with_capacity(self.priorities.len());
        for priority in self.priorities {
            if !priorities.contains(&priority) {
                priorities.push(priority);
            }
        }
        self.priorities = priorities;

        if self.due.is_some() && (self.due_from.is_some() || self.due_to.is_some()) {
            return Err(DomainError::Validation(
                "due preset cannot be combined with due_from or due_to".into(),
            ));
        }

        if self.assignee == AssigneeFilter::Mine
            && self.list_kind.is_some_and(|kind| kind != ListKind::Tasks)
        {
            return Err(DomainError::Validation(
                "mine assignee filter is only allowed for tasks lists".into(),
            ));
        }

        Ok(self)
    }
}

/// Область видимости сохранённого вида.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedViewScope {
    /// Семейный вид, видимый всем участникам household.
    Household,
    /// Личный вид конкретного участника.
    Personal,
}

/// Сохранённый вид с набором фильтров.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedView {
    /// Идентификатор вида.
    pub id: Uuid,
    /// Идентификатор household.
    pub household_id: Uuid,
    /// Область видимости.
    pub scope: SavedViewScope,
    /// Владелец для личного вида (`None` для `Household`).
    pub owner_user_id: Option<Uuid>,
    /// Название вида.
    pub name: String,
    /// Спецификация фильтра.
    pub filter: FilterSpec,
    /// Время создания.
    pub created_at: DateTime<Utc>,
    /// Время последнего обновления.
    pub updated_at: DateTime<Utc>,
}

/// Встроенные пресеты экрана «📌 Виды» (все по открытым задачам `ListKind::Tasks`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltInPreset {
    /// Просроченные задачи.
    Overdue,
    /// Срочные и важные задачи.
    UrgentHigh,
    /// Общие задачи без исполнителя.
    Unassigned,
    /// Задачи без срока.
    NoDue,
}

impl BuiltInPreset {
    /// Получить точную спецификацию фильтра для встроенного пресета.
    pub fn filter_spec(&self) -> FilterSpec {
        match self {
            Self::Overdue => FilterSpec {
                status: StatusQuery::Open,
                list_kind: Some(ListKind::Tasks),
                due: Some(DuePreset::Overdue),
                sort: SearchSort::DueAsc,
                ..FilterSpec::default()
            },
            Self::UrgentHigh => FilterSpec {
                status: StatusQuery::Open,
                list_kind: Some(ListKind::Tasks),
                priorities: vec![ItemPriority::Urgent, ItemPriority::High],
                sort: SearchSort::PriorityDesc,
                ..FilterSpec::default()
            },
            Self::Unassigned => FilterSpec {
                status: StatusQuery::Open,
                list_kind: Some(ListKind::Tasks),
                assignee: AssigneeFilter::Unassigned,
                sort: SearchSort::DueAsc,
                ..FilterSpec::default()
            },
            Self::NoDue => FilterSpec {
                status: StatusQuery::Open,
                list_kind: Some(ListKind::Tasks),
                due: Some(DuePreset::NoDue),
                sort: SearchSort::DueAsc,
                ..FilterSpec::default()
            },
        }
    }
}

/// Локальные границы для расчёта относительных пресетов `DuePreset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DuePresetBounds {
    /// Сегодняшняя дата в `viewer_tz`.
    pub today: NaiveDate,
    /// Завтрашняя дата в `viewer_tz`.
    pub tomorrow: NaiveDate,
    /// Послезавтрашняя дата в `viewer_tz`.
    pub day_after: NaiveDate,
    /// Дата через 7 дней (`today + 7`) в `viewer_tz`.
    pub plus_7: NaiveDate,
    /// Начало `today` в `viewer_tz` (в UTC).
    pub today_start: DateTime<Utc>,
    /// Начало `tomorrow` в `viewer_tz` (в UTC).
    pub tomorrow_start: DateTime<Utc>,
    /// Начало `day_after` в `viewer_tz` (в UTC).
    pub day_after_start: DateTime<Utc>,
    /// Начало `plus_7` в `viewer_tz` (в UTC).
    pub plus_7_start: DateTime<Utc>,
    /// Сегодняшняя дата в `household_tz`.
    pub household_today: NaiveDate,
}

impl DuePresetBounds {
    /// Вычислить локальные границы пресетов сроков из `now`, пояса
    /// пользователя (`viewer_tz`) и пояса household (`household_tz`).
    pub fn compute(now: DateTime<Utc>, viewer_tz: Tz, household_tz: Tz) -> Self {
        let today = now.with_timezone(&viewer_tz).date_naive();
        let tomorrow = today + Duration::days(1);
        let day_after = today + Duration::days(2);
        let plus_7 = today + Duration::days(7);
        let household_today = now.with_timezone(&household_tz).date_naive();

        Self {
            today,
            tomorrow,
            day_after,
            plus_7,
            today_start: start_of_day(viewer_tz, today),
            tomorrow_start: start_of_day(viewer_tz, tomorrow),
            day_after_start: start_of_day(viewer_tz, day_after),
            plus_7_start: start_of_day(viewer_tz, plus_7),
            household_today,
        }
    }
}

/// Фильтры поиска.
#[derive(Debug, Clone)]
pub struct SearchFilters {
    /// Спецификация фильтров и сортировки.
    pub spec: FilterSpec,
    /// Участник, от имени которого выполняется поиск (нужен для `AssigneeFilter::Mine`).
    pub viewer_user_id: Option<Uuid>,
    /// Размер страницы.
    pub limit: i64,
    /// Курсор.
    pub cursor: Option<SearchCursor>,
}

impl Default for SearchFilters {
    fn default() -> Self {
        Self {
            spec: FilterSpec::default(),
            viewer_user_id: None,
            limit: DEFAULT_LIMIT,
            cursor: None,
        }
    }
}

impl SearchFilters {
    /// Проверить размер страницы.
    pub fn validate(&self) -> Result<(), DomainError> {
        if !(1..=MAX_LIMIT).contains(&self.limit) {
            return Err(DomainError::Validation(format!(
                "limit must be between 1 and {MAX_LIMIT}"
            )));
        }
        Ok(())
    }
}

/// Курсор поиска: режим сортировки, якоря и идентификатор.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchCursor {
    /// Режим сортировки.
    #[serde(default)]
    pub sort: SearchSort,
    /// Был ли в запросе текстовый `q` (`None` у legacy-курсоров `v0.3.2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_query: Option<bool>,
    /// Релевантность.
    #[serde(default)]
    pub rank: f64,
    /// Срок сортировки; для элементов без срока — `9999-12-31` (как в SQL
    /// запроса поиска).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<DateTime<Utc>>,
    /// Приоритет.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<ItemPriority>,
    /// Время создания.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    /// Время обновления.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    /// Идентификатор.
    pub id: Uuid,
}

impl SearchCursor {
    /// Проверить совместимость курсора с выбранной сортировкой, наличием
    /// текстового запроса `q` и заполненностью обязательных якорей.
    pub fn validate_for(&self, sort: SearchSort, has_query: bool) -> Result<(), DomainError> {
        if self.sort != sort {
            return Err(DomainError::Validation(
                "search cursor does not match sort order".into(),
            ));
        }

        match sort {
            SearchSort::Default => {
                if self.has_query.is_some_and(|flag| flag != has_query) {
                    return Err(DomainError::Validation(
                        "search cursor does not match query mode".into(),
                    ));
                }
                if self.due.is_none() || !self.rank.is_finite() {
                    return Err(DomainError::Validation("incomplete search cursor".into()));
                }
            }
            SearchSort::DueAsc | SearchSort::PriorityDesc => {
                if self.due.is_none() || self.priority.is_none() {
                    return Err(DomainError::Validation("incomplete search cursor".into()));
                }
            }
            SearchSort::CreatedDesc => {
                if self.created_at.is_none() {
                    return Err(DomainError::Validation("incomplete search cursor".into()));
                }
            }
            SearchSort::UpdatedDesc => {
                if self.updated_at.is_none() {
                    return Err(DomainError::Validation("incomplete search cursor".into()));
                }
            }
        }

        Ok(())
    }
}

/// Закодировать курсор в base64url.
pub fn encode_cursor(cursor: &SearchCursor) -> Result<String, DomainError> {
    let json = serde_json::to_vec(cursor)
        .map_err(|error| DomainError::Validation(format!("invalid cursor: {error}")))?;
    Ok(URL_SAFE_NO_PAD.encode(json))
}

/// Декодировать курсор из base64url.
pub fn decode_cursor(value: &str) -> Result<SearchCursor, DomainError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| DomainError::Validation("invalid search cursor".into()))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| DomainError::Validation("invalid search cursor".into()))
}

/// Граница диапазона сроков.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueBound {
    /// Включающее начало.
    From,
    /// Исключающий конец.
    To,
}

/// Разобрать границу диапазона сроков.
///
/// Дата `YYYY-MM-DD` трактуется в часовом поясе household: `From` — локальная
/// полночь дня, `To` — локальная полночь следующего дня. Диапазон
/// полуоткрытый, поэтому последняя секунда дня не теряется. Значение RFC 3339 —
/// точный момент: `From` включается, `To` исключается.
pub fn parse_due_bound(
    value: Option<&str>,
    bound: DueBound,
    timezone: Tz,
) -> Result<Option<DateTime<Utc>>, DomainError> {
    let Some(value) = value else {
        return Ok(None);
    };

    if let Ok(at) = DateTime::parse_from_rfc3339(value) {
        return Ok(Some(at.with_timezone(&Utc)));
    }

    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|_| DomainError::Validation("due bound must be RFC 3339 or YYYY-MM-DD".into()))?;
    let day = match bound {
        DueBound::From => date,
        DueBound::To => date.succ_opt().ok_or_else(|| {
            DomainError::Validation("due bound is out of the supported date range".into())
        })?,
    };
    let midnight = chrono::NaiveTime::from_hms_opt(0, 0, 0).expect("valid time");
    Ok(Some(resolve_local(timezone, day, midnight)?))
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use chrono_tz::Europe::Moscow;

    use super::*;

    #[test]
    fn date_bounds_use_household_timezone_half_open() {
        let from = parse_due_bound(Some("2026-11-02"), DueBound::From, Moscow)
            .expect("from bound")
            .expect("some");
        let to = parse_due_bound(Some("2026-11-02"), DueBound::To, Moscow)
            .expect("to bound")
            .expect("some");

        // 00:00 и 01:00 MSK 2/3 ноября в UTC.
        assert_eq!(from, Utc.with_ymd_and_hms(2026, 11, 1, 21, 0, 0).unwrap());
        assert_eq!(to, Utc.with_ymd_and_hms(2026, 11, 2, 21, 0, 0).unwrap());
    }

    #[test]
    fn rfc3339_bound_is_exact_instant() {
        let from = parse_due_bound(Some("2026-11-02T00:30:00+03:00"), DueBound::From, Moscow)
            .expect("from bound")
            .expect("some");
        assert_eq!(from, Utc.with_ymd_and_hms(2026, 11, 1, 21, 30, 0).unwrap());
    }

    #[test]
    fn missing_and_invalid_bounds() {
        assert!(
            parse_due_bound(None, DueBound::From, Moscow)
                .expect("none bound")
                .is_none()
        );
        assert!(parse_due_bound(Some("2026-13-01"), DueBound::From, Moscow).is_err());
        assert!(parse_due_bound(Some("nope"), DueBound::To, Moscow).is_err());
    }

    #[test]
    fn filter_spec_normalizes_query_and_validates_length() {
        let empty = FilterSpec {
            q: Some("   \t  ".into()),
            ..FilterSpec::default()
        }
        .normalize_and_validate()
        .expect("whitespace query normalizes to none");
        assert_eq!(empty.q, None);

        let exact = FilterSpec {
            q: Some(format!("  {}  ", "а".repeat(MAX_QUERY))),
            ..FilterSpec::default()
        }
        .normalize_and_validate()
        .expect("exact MAX_QUERY chars is valid");
        assert_eq!(
            exact.q.as_deref().map(|s| s.chars().count()),
            Some(MAX_QUERY)
        );

        let too_long = FilterSpec {
            q: Some("а".repeat(MAX_QUERY + 1)),
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(matches!(too_long, Err(DomainError::Validation(_))));

        let with_nul = FilterSpec {
            q: Some("молоко\0хлеб".into()),
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(matches!(with_nul, Err(DomainError::Validation(_))));

        let only_nul = FilterSpec {
            q: Some("\0".into()),
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(matches!(only_nul, Err(DomainError::Validation(_))));
    }

    #[test]
    fn filter_spec_normalizes_and_validates_tags() {
        let valid = FilterSpec {
            tags: vec!["  Дом ".into(), "дом".into(), "Работа".into()],
            ..FilterSpec::default()
        }
        .normalize_and_validate()
        .expect("valid tags");
        assert_eq!(valid.tags, vec!["дом".to_owned(), "работа".to_owned()]);

        let too_many_before_dedup = FilterSpec {
            tags: vec!["дом".into(); 11],
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(matches!(
            too_many_before_dedup,
            Err(DomainError::Validation(_))
        ));

        let empty_tag = FilterSpec {
            tags: vec!["   ".into()],
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(matches!(empty_tag, Err(DomainError::Validation(_))));

        let too_long_tag = FilterSpec {
            tags: vec!["т".repeat(33)],
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(matches!(too_long_tag, Err(DomainError::Validation(_))));

        let control_only_tag = FilterSpec {
            tags: vec!["\u{0007}".into()],
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(matches!(control_only_tag, Err(DomainError::Validation(_))));
    }

    #[test]
    fn filter_spec_deduplicates_priorities_preserving_order() {
        let normalized = FilterSpec {
            priorities: vec![
                ItemPriority::Urgent,
                ItemPriority::High,
                ItemPriority::Urgent,
                ItemPriority::Low,
                ItemPriority::High,
            ],
            ..FilterSpec::default()
        }
        .normalize_and_validate()
        .expect("valid priorities");
        assert_eq!(
            normalized.priorities,
            vec![ItemPriority::Urgent, ItemPriority::High, ItemPriority::Low]
        );
    }

    #[test]
    fn filter_spec_rejects_due_preset_combined_with_bounds() {
        let now = Utc.with_ymd_and_hms(2026, 11, 2, 10, 0, 0).unwrap();
        let with_from = FilterSpec {
            due: Some(DuePreset::Today),
            due_from: Some(now),
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(matches!(with_from, Err(DomainError::Validation(_))));

        let with_to = FilterSpec {
            due: Some(DuePreset::NoDue),
            due_to: Some(now),
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(matches!(with_to, Err(DomainError::Validation(_))));
    }

    #[test]
    fn filter_spec_allows_empty_or_inverted_due_range() {
        let from = Utc.with_ymd_and_hms(2026, 11, 5, 10, 0, 0).unwrap();
        let to = Utc.with_ymd_and_hms(2026, 11, 2, 10, 0, 0).unwrap();
        let equal = FilterSpec {
            due_from: Some(from),
            due_to: Some(from),
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(equal.is_ok());

        let inverted = FilterSpec {
            due_from: Some(from),
            due_to: Some(to),
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(inverted.is_ok());
    }

    #[test]
    fn filter_spec_rejects_mine_with_non_tasks_list_kind() {
        for kind in [ListKind::Shopping, ListKind::Checklist, ListKind::Events] {
            let result = FilterSpec {
                assignee: AssigneeFilter::Mine,
                list_kind: Some(kind),
                ..FilterSpec::default()
            }
            .normalize_and_validate();
            assert!(
                matches!(result, Err(DomainError::Validation(_))),
                "expected error for {kind:?}"
            );
        }

        let tasks_ok = FilterSpec {
            assignee: AssigneeFilter::Mine,
            list_kind: Some(ListKind::Tasks),
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(tasks_ok.is_ok());

        let none_ok = FilterSpec {
            assignee: AssigneeFilter::Mine,
            list_kind: None,
            ..FilterSpec::default()
        }
        .normalize_and_validate();
        assert!(none_ok.is_ok());
    }

    #[test]
    fn built_in_presets_match_design_table() {
        assert_eq!(
            BuiltInPreset::Overdue.filter_spec(),
            FilterSpec {
                status: StatusQuery::Open,
                list_kind: Some(ListKind::Tasks),
                due: Some(DuePreset::Overdue),
                sort: SearchSort::DueAsc,
                ..FilterSpec::default()
            }
        );
        assert_eq!(
            BuiltInPreset::UrgentHigh.filter_spec(),
            FilterSpec {
                status: StatusQuery::Open,
                list_kind: Some(ListKind::Tasks),
                priorities: vec![ItemPriority::Urgent, ItemPriority::High],
                sort: SearchSort::PriorityDesc,
                ..FilterSpec::default()
            }
        );
        assert_eq!(
            BuiltInPreset::Unassigned.filter_spec(),
            FilterSpec {
                status: StatusQuery::Open,
                list_kind: Some(ListKind::Tasks),
                assignee: AssigneeFilter::Unassigned,
                sort: SearchSort::DueAsc,
                ..FilterSpec::default()
            }
        );
        assert_eq!(
            BuiltInPreset::NoDue.filter_spec(),
            FilterSpec {
                status: StatusQuery::Open,
                list_kind: Some(ListKind::Tasks),
                due: Some(DuePreset::NoDue),
                sort: SearchSort::DueAsc,
                ..FilterSpec::default()
            }
        );
    }

    #[test]
    fn filter_spec_and_saved_view_json_roundtrip() {
        let user_id = Uuid::now_v7();
        let list_id = Uuid::now_v7();
        let spec = FilterSpec {
            q: Some("молоко".into()),
            status: StatusQuery::All,
            list_kind: Some(ListKind::Tasks),
            list_id: Some(list_id),
            assignee: AssigneeFilter::User(user_id),
            priorities: vec![ItemPriority::Urgent, ItemPriority::High],
            tags: vec!["дом".into()],
            due: Some(DuePreset::Next7Days),
            due_from: None,
            due_to: None,
            sort: SearchSort::PriorityDesc,
        };

        let json = serde_json::to_string(&spec).expect("serialize filter");
        assert!(json.contains("\"next_7_days\""), "json was: {json}");
        let decoded: FilterSpec = serde_json::from_str(&json).expect("deserialize filter");
        assert_eq!(decoded, spec);

        // Пустой JSON-объект десериализуется в значения по умолчанию.
        let from_empty: FilterSpec = serde_json::from_str("{}").expect("deserialize empty");
        assert_eq!(from_empty, FilterSpec::default());

        let now = Utc.with_ymd_and_hms(2026, 11, 2, 10, 0, 0).unwrap();
        let view = SavedView {
            id: Uuid::now_v7(),
            household_id: Uuid::now_v7(),
            scope: SavedViewScope::Personal,
            owner_user_id: Some(user_id),
            name: "Мои задачи".into(),
            filter: spec,
            created_at: now,
            updated_at: now,
        };
        let view_json = serde_json::to_string(&view).expect("serialize saved view");
        let decoded_view: SavedView =
            serde_json::from_str(&view_json).expect("deserialize saved view");
        assert_eq!(decoded_view, view);
    }

    #[test]
    fn search_cursor_roundtrip_all_sorts() {
        let ts = Utc.with_ymd_and_hms(2026, 11, 2, 10, 0, 0).unwrap();
        let id = Uuid::now_v7();

        let cases = [
            (
                SearchCursor {
                    sort: SearchSort::Default,
                    has_query: Some(true),
                    rank: 1.5,
                    due: Some(ts),
                    priority: None,
                    created_at: None,
                    updated_at: None,
                    id,
                },
                SearchSort::Default,
                true,
            ),
            (
                SearchCursor {
                    sort: SearchSort::DueAsc,
                    has_query: Some(false),
                    rank: 0.0,
                    due: Some(ts),
                    priority: Some(ItemPriority::High),
                    created_at: None,
                    updated_at: None,
                    id,
                },
                SearchSort::DueAsc,
                false,
            ),
            (
                SearchCursor {
                    sort: SearchSort::PriorityDesc,
                    has_query: Some(true),
                    rank: 0.5,
                    due: Some(ts),
                    priority: Some(ItemPriority::Urgent),
                    created_at: None,
                    updated_at: None,
                    id,
                },
                SearchSort::PriorityDesc,
                true,
            ),
            (
                SearchCursor {
                    sort: SearchSort::CreatedDesc,
                    has_query: Some(false),
                    rank: 0.0,
                    due: None,
                    priority: None,
                    created_at: Some(ts),
                    updated_at: None,
                    id,
                },
                SearchSort::CreatedDesc,
                false,
            ),
            (
                SearchCursor {
                    sort: SearchSort::UpdatedDesc,
                    has_query: Some(false),
                    rank: 0.0,
                    due: None,
                    priority: None,
                    created_at: None,
                    updated_at: Some(ts),
                    id,
                },
                SearchSort::UpdatedDesc,
                false,
            ),
        ];

        for (cursor, sort, has_query) in cases {
            let encoded = encode_cursor(&cursor).expect("encode cursor");
            let decoded = decode_cursor(&encoded).expect("decode cursor");
            assert_eq!(decoded, cursor);
            decoded
                .validate_for(sort, has_query)
                .expect("cursor validates for its own sort");
        }
    }

    #[test]
    fn search_cursor_accepts_legacy_v0_3_2_format() {
        let id = Uuid::now_v7();
        let legacy_json = format!(r#"{{"rank":0.5,"due":"2026-11-02T10:00:00Z","id":"{id}"}}"#);
        let encoded = URL_SAFE_NO_PAD.encode(legacy_json.as_bytes());

        let decoded = decode_cursor(&encoded).expect("decode legacy cursor");
        assert_eq!(decoded.sort, SearchSort::Default);
        assert_eq!(decoded.has_query, None);
        assert_eq!(decoded.rank, 0.5);
        assert_eq!(
            decoded.due,
            Some(Utc.with_ymd_and_hms(2026, 11, 2, 10, 0, 0).unwrap())
        );
        assert_eq!(decoded.id, id);

        decoded
            .validate_for(SearchSort::Default, true)
            .expect("legacy cursor valid with query");
        decoded
            .validate_for(SearchSort::Default, false)
            .expect("legacy cursor valid without query");
        assert!(matches!(
            decoded.validate_for(SearchSort::DueAsc, false),
            Err(DomainError::Validation(_))
        ));
    }

    #[test]
    fn search_cursor_rejects_mismatched_sort_query_anchors_and_non_finite_rank() {
        let ts = Utc.with_ymd_and_hms(2026, 11, 2, 10, 0, 0).unwrap();
        let id = Uuid::now_v7();

        let default_with_query = SearchCursor {
            sort: SearchSort::Default,
            has_query: Some(true),
            rank: 1.0,
            due: Some(ts),
            priority: None,
            created_at: None,
            updated_at: None,
            id,
        };
        assert!(matches!(
            default_with_query.validate_for(SearchSort::Default, false),
            Err(DomainError::Validation(_))
        ));
        assert!(matches!(
            default_with_query.validate_for(SearchSort::CreatedDesc, true),
            Err(DomainError::Validation(_))
        ));

        let non_finite_rank = SearchCursor {
            rank: f64::NAN,
            ..default_with_query.clone()
        };
        assert!(matches!(
            non_finite_rank.validate_for(SearchSort::Default, true),
            Err(DomainError::Validation(_))
        ));
        let inf_rank = SearchCursor {
            rank: f64::INFINITY,
            ..default_with_query.clone()
        };
        assert!(matches!(
            inf_rank.validate_for(SearchSort::Default, true),
            Err(DomainError::Validation(_))
        ));
        let neg_inf_rank = SearchCursor {
            rank: f64::NEG_INFINITY,
            ..default_with_query.clone()
        };
        assert!(matches!(
            neg_inf_rank.validate_for(SearchSort::Default, true),
            Err(DomainError::Validation(_))
        ));

        let missing_due = SearchCursor {
            due: None,
            ..default_with_query
        };
        assert!(matches!(
            missing_due.validate_for(SearchSort::Default, true),
            Err(DomainError::Validation(_))
        ));

        let missing_priority_due_asc = SearchCursor {
            sort: SearchSort::DueAsc,
            has_query: Some(false),
            rank: 0.0,
            due: Some(ts),
            priority: None,
            created_at: None,
            updated_at: None,
            id,
        };
        assert!(matches!(
            missing_priority_due_asc.validate_for(SearchSort::DueAsc, false),
            Err(DomainError::Validation(_))
        ));

        let missing_due_priority_desc = SearchCursor {
            sort: SearchSort::PriorityDesc,
            has_query: Some(false),
            rank: 0.0,
            due: None,
            priority: Some(ItemPriority::Urgent),
            created_at: None,
            updated_at: None,
            id,
        };
        assert!(matches!(
            missing_due_priority_desc.validate_for(SearchSort::PriorityDesc, false),
            Err(DomainError::Validation(_))
        ));

        let missing_created = SearchCursor {
            sort: SearchSort::CreatedDesc,
            has_query: Some(false),
            rank: 0.0,
            due: None,
            priority: None,
            created_at: None,
            updated_at: None,
            id,
        };
        assert!(matches!(
            missing_created.validate_for(SearchSort::CreatedDesc, false),
            Err(DomainError::Validation(_))
        ));

        let missing_updated = SearchCursor {
            sort: SearchSort::UpdatedDesc,
            has_query: Some(false),
            rank: 0.0,
            due: None,
            priority: None,
            created_at: None,
            updated_at: None,
            id,
        };
        assert!(matches!(
            missing_updated.validate_for(SearchSort::UpdatedDesc, false),
            Err(DomainError::Validation(_))
        ));
    }

    #[test]
    fn decode_cursor_rejects_invalid_rank_json_values() {
        let id = Uuid::now_v7();
        for bad_json in [
            format!(r#"{{"rank":"abc","due":"2026-11-02T10:00:00Z","id":"{id}"}}"#),
            format!(r#"{{"rank":null,"due":"2026-11-02T10:00:00Z","id":"{id}"}}"#),
            format!(r#"{{"rank":NaN,"due":"2026-11-02T10:00:00Z","id":"{id}"}}"#),
        ] {
            let encoded = URL_SAFE_NO_PAD.encode(bad_json.as_bytes());
            assert!(
                matches!(decode_cursor(&encoded), Err(DomainError::Validation(_))),
                "expected decode_cursor to reject {bad_json}"
            );
        }
    }

    #[test]
    fn due_preset_bounds_handles_dst_missing_midnight_and_fall_back() {
        use chrono_tz::America::Havana;

        // 2026-03-08 в America/Havana: переход на летнее время 00:00 -> 01:00 (полночи нет).
        let spring_now = Utc.with_ymd_and_hms(2026, 3, 8, 15, 0, 0).unwrap();
        let spring = DuePresetBounds::compute(spring_now, Havana, Havana);
        assert_eq!(spring.today, NaiveDate::from_ymd_opt(2026, 3, 8).unwrap());
        assert_eq!(
            spring.tomorrow,
            NaiveDate::from_ymd_opt(2026, 3, 9).unwrap()
        );
        assert_eq!(
            spring.day_after,
            NaiveDate::from_ymd_opt(2026, 3, 10).unwrap()
        );
        assert_eq!(spring.plus_7, NaiveDate::from_ymd_opt(2026, 3, 15).unwrap());
        // Первый существующий час 2026-03-08 в Havana — 01:00 CDT (UTC-4) = 05:00 UTC.
        assert_eq!(
            spring.today_start,
            Utc.with_ymd_and_hms(2026, 3, 8, 5, 0, 0).unwrap()
        );
        // 2026-03-09 00:00 CDT (UTC-4) = 04:00 UTC (23-часовой день).
        assert_eq!(
            spring.tomorrow_start,
            Utc.with_ymd_and_hms(2026, 3, 9, 4, 0, 0).unwrap()
        );
        assert_eq!(
            spring.day_after_start,
            Utc.with_ymd_and_hms(2026, 3, 10, 4, 0, 0).unwrap()
        );
        assert_eq!(
            spring.plus_7_start,
            Utc.with_ymd_and_hms(2026, 3, 15, 4, 0, 0).unwrap()
        );

        // 2026-11-01 в America/Havana: возврат на зимнее время (повтор часа, 25-часовой день).
        let fall_now = Utc.with_ymd_and_hms(2026, 11, 1, 15, 0, 0).unwrap();
        let fall = DuePresetBounds::compute(fall_now, Havana, Havana);
        assert_eq!(
            fall.today_start,
            Utc.with_ymd_and_hms(2026, 11, 1, 4, 0, 0).unwrap()
        );
        assert_eq!(
            fall.tomorrow_start,
            Utc.with_ymd_and_hms(2026, 11, 2, 5, 0, 0).unwrap()
        );
    }

    #[test]
    fn due_preset_bounds_separates_viewer_and_household_timezones() {
        use chrono_tz::Asia::Vladivostok;

        // 18:00 UTC 2 ноября = 21:00 MSK (2 ноября) и 04:00 VLAT (3 ноября).
        let now = Utc.with_ymd_and_hms(2026, 11, 2, 18, 0, 0).unwrap();
        let bounds = DuePresetBounds::compute(now, Vladivostok, Moscow);

        assert_eq!(bounds.today, NaiveDate::from_ymd_opt(2026, 11, 3).unwrap());
        assert_eq!(
            bounds.tomorrow,
            NaiveDate::from_ymd_opt(2026, 11, 4).unwrap()
        );
        assert_eq!(
            bounds.day_after,
            NaiveDate::from_ymd_opt(2026, 11, 5).unwrap()
        );
        assert_eq!(
            bounds.plus_7,
            NaiveDate::from_ymd_opt(2026, 11, 10).unwrap()
        );
        assert_eq!(
            bounds.household_today,
            NaiveDate::from_ymd_opt(2026, 11, 2).unwrap()
        );
        assert_eq!(
            bounds.today_start,
            Utc.with_ymd_and_hms(2026, 11, 2, 14, 0, 0).unwrap()
        );
        assert_eq!(
            bounds.tomorrow_start,
            Utc.with_ymd_and_hms(2026, 11, 3, 14, 0, 0).unwrap()
        );
        assert_eq!(
            bounds.day_after_start,
            Utc.with_ymd_and_hms(2026, 11, 4, 14, 0, 0).unwrap()
        );
        assert_eq!(
            bounds.plus_7_start,
            Utc.with_ymd_and_hms(2026, 11, 9, 14, 0, 0).unwrap()
        );
    }
}
