//! Поиск и фильтры.

use axum::Json;
use axum::extract::{RawQuery, State};
use uuid::Uuid;

use crate::auth::tokens::AuthContext;
use crate::domain::models::{ItemPriority, ListKind};
use crate::domain::recurrence::parse_timezone;
use crate::domain::search::{
    AssigneeFilter, DEFAULT_LIMIT, DueBound, DuePreset, FilterSpec, SearchCursor, SearchFilters,
    SearchSort, StatusQuery, decode_cursor, parse_due_bound,
};
use crate::storage::repositories::{households, items};

use super::super::error::ApiError;
use super::super::router::AppState;
use super::dto::{ItemResponse, SearchItemResponse, SearchResponse};
use super::{connection, ensure_active_member_user, parse_uuid, require_read};

/// Разобранные параметры строки запроса `GET /api/v1/search`.
#[derive(Debug)]
struct ParsedSearchQuery {
    q: Option<String>,
    status: StatusQuery,
    list_kind: Option<ListKind>,
    list_id: Option<Uuid>,
    assignee: AssigneeFilter,
    mine_for: Option<Uuid>,
    priorities: Vec<ItemPriority>,
    tags: Vec<String>,
    due: Option<DuePreset>,
    due_from: Option<String>,
    due_to: Option<String>,
    sort: SearchSort,
    limit: i64,
    cursor: Option<SearchCursor>,
}

fn set_once(slot: &mut Option<String>, value: String, field: &str) -> Result<(), ApiError> {
    if slot.is_some() {
        return Err(ApiError::validation(format!(
            "duplicate query parameter: {field}"
        )));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_priority(value: &str) -> Result<ItemPriority, ApiError> {
    match value {
        "low" => Ok(ItemPriority::Low),
        "normal" => Ok(ItemPriority::Normal),
        "high" => Ok(ItemPriority::High),
        "urgent" => Ok(ItemPriority::Urgent),
        _ => Err(ApiError::validation(
            "priority must be one of low, normal, high or urgent",
        )),
    }
}

fn parse_list_kind(value: &str) -> Result<ListKind, ApiError> {
    match value {
        "tasks" => Ok(ListKind::Tasks),
        "shopping" => Ok(ListKind::Shopping),
        "checklist" => Ok(ListKind::Checklist),
        "events" => Ok(ListKind::Events),
        _ => Err(ApiError::validation(
            "list_kind must be one of tasks, shopping, checklist or events",
        )),
    }
}

fn parse_due_preset(value: &str) -> Result<DuePreset, ApiError> {
    match value {
        "overdue" => Ok(DuePreset::Overdue),
        "today" => Ok(DuePreset::Today),
        "tomorrow" => Ok(DuePreset::Tomorrow),
        "next_7_days" => Ok(DuePreset::Next7Days),
        "no_due" => Ok(DuePreset::NoDue),
        "has_due" => Ok(DuePreset::HasDue),
        _ => Err(ApiError::validation(
            "due must be one of overdue, today, tomorrow, next_7_days, no_due or has_due",
        )),
    }
}

fn parse_sort(value: &str) -> Result<SearchSort, ApiError> {
    match value {
        "default" => Ok(SearchSort::Default),
        "due_asc" => Ok(SearchSort::DueAsc),
        "priority_desc" => Ok(SearchSort::PriorityDesc),
        "created_desc" => Ok(SearchSort::CreatedDesc),
        "updated_desc" => Ok(SearchSort::UpdatedDesc),
        _ => Err(ApiError::validation(
            "sort must be one of default, due_asc, priority_desc, created_desc or updated_desc",
        )),
    }
}

fn parse_search_query(raw: Option<&str>) -> Result<ParsedSearchQuery, ApiError> {
    let mut q = None;
    let mut status_raw = None;
    let mut list_kind_raw = None;
    let mut list_id_raw = None;
    let mut assignee_user_id_raw = None;
    let mut mine_for_raw = None;
    let mut unassigned_raw = None;
    let mut due_raw = None;
    let mut due_from = None;
    let mut due_to = None;
    let mut sort_raw = None;
    let mut limit_raw = None;
    let mut cursor_raw = None;
    let mut priorities = Vec::new();
    let mut tags = Vec::new();

    if let Some(raw) = raw {
        for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
            match key.as_ref() {
                "q" => set_once(&mut q, value.into_owned(), "q")?,
                "status" => set_once(&mut status_raw, value.into_owned(), "status")?,
                "list_kind" => set_once(&mut list_kind_raw, value.into_owned(), "list_kind")?,
                "list_id" => set_once(&mut list_id_raw, value.into_owned(), "list_id")?,
                "assignee_user_id" => set_once(
                    &mut assignee_user_id_raw,
                    value.into_owned(),
                    "assignee_user_id",
                )?,
                "mine_for" => set_once(&mut mine_for_raw, value.into_owned(), "mine_for")?,
                "unassigned" => set_once(&mut unassigned_raw, value.into_owned(), "unassigned")?,
                "due" => set_once(&mut due_raw, value.into_owned(), "due")?,
                "due_from" => set_once(&mut due_from, value.into_owned(), "due_from")?,
                "due_to" => set_once(&mut due_to, value.into_owned(), "due_to")?,
                "sort" => set_once(&mut sort_raw, value.into_owned(), "sort")?,
                "limit" => set_once(&mut limit_raw, value.into_owned(), "limit")?,
                "cursor" => set_once(&mut cursor_raw, value.into_owned(), "cursor")?,
                "priority" => priorities.push(parse_priority(&value)?),
                "tag" if !value.trim().is_empty() => tags.push(value.into_owned()),
                // Неизвестные query-ключи игнорируются для обратной совместимости.
                _ => {}
            }
        }
    }

    let status = match status_raw.as_deref() {
        None | Some("open") => StatusQuery::Open,
        Some("done") => StatusQuery::Done,
        Some("all") => StatusQuery::All,
        Some(_) => {
            return Err(ApiError::validation(
                "status must be one of open, done or all",
            ));
        }
    };

    let list_kind = list_kind_raw.as_deref().map(parse_list_kind).transpose()?;
    let list_id = parse_uuid(list_id_raw.as_deref(), "list_id")?;
    let assignee_user_id = parse_uuid(assignee_user_id_raw.as_deref(), "assignee_user_id")?;
    let mine_for = parse_uuid(mine_for_raw.as_deref(), "mine_for")?;

    let unassigned = match unassigned_raw.as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return Err(ApiError::validation("unassigned must be true or false")),
    };

    if mine_for.is_some() && assignee_user_id.is_some() {
        return Err(ApiError::validation(
            "mine_for and assignee_user_id cannot be combined",
        ));
    }
    if unassigned && (mine_for.is_some() || assignee_user_id.is_some()) {
        return Err(ApiError::validation(
            "unassigned=true cannot be combined with assignee_user_id or mine_for",
        ));
    }

    let assignee = match (mine_for, unassigned, assignee_user_id) {
        (Some(_), _, _) => AssigneeFilter::Mine,
        (None, true, _) => AssigneeFilter::Unassigned,
        (None, false, Some(uid)) => AssigneeFilter::User(uid),
        (None, false, None) => AssigneeFilter::Any,
    };

    let due = due_raw.as_deref().map(parse_due_preset).transpose()?;
    let sort = match sort_raw.as_deref() {
        None => SearchSort::Default,
        Some(value) => parse_sort(value)?,
    };

    let limit = match limit_raw.as_deref() {
        Some(value) => value
            .parse::<i64>()
            .map_err(|_| ApiError::validation("limit must be an integer"))?,
        None => DEFAULT_LIMIT,
    };

    let cursor = cursor_raw.as_deref().map(decode_cursor).transpose()?;

    Ok(ParsedSearchQuery {
        q,
        status,
        list_kind,
        list_id,
        assignee,
        mine_for,
        priorities,
        tags,
        due,
        due_from,
        due_to,
        sort,
        limit,
        cursor,
    })
}

/// `GET /api/v1/search`.
pub async fn search(
    State(state): State<AppState>,
    auth: AuthContext,
    RawQuery(raw_query): RawQuery,
) -> Result<Json<SearchResponse>, ApiError> {
    require_read(&state, &auth).await?;

    let parsed = parse_search_query(raw_query.as_deref())?;

    let mut conn = connection(&state).await?;
    let viewer = match parsed.mine_for {
        Some(uid) => {
            Some(ensure_active_member_user(&mut conn, auth.household_id, uid, "mine_for").await?)
        }
        None => None,
    };
    let household = households::get(&mut conn, auth.household_id).await?;
    let viewer_tz_name = viewer
        .as_ref()
        .and_then(|user| user.timezone.as_deref())
        .unwrap_or(&household.timezone);
    let viewer_tz = parse_timezone(viewer_tz_name)?;

    let spec = FilterSpec {
        q: parsed.q,
        status: parsed.status,
        list_kind: parsed.list_kind,
        list_id: parsed.list_id,
        assignee: parsed.assignee,
        priorities: parsed.priorities,
        tags: parsed.tags,
        due: parsed.due,
        // Даты разбираются в целевом часовом поясе (личном при mine_for или household),
        // интервал полуоткрытый.
        due_from: parse_due_bound(parsed.due_from.as_deref(), DueBound::From, viewer_tz)?,
        due_to: parse_due_bound(parsed.due_to.as_deref(), DueBound::To, viewer_tz)?,
        sort: parsed.sort,
    }
    .normalize_and_validate()?;

    let filters = SearchFilters {
        spec,
        viewer_user_id: parsed.mine_for,
        limit: parsed.limit,
        cursor: parsed.cursor,
    };
    filters.validate()?;

    let (hits, next_cursor) = items::search(
        &mut conn,
        auth.household_id,
        viewer_tz_name,
        &household.timezone,
        state.now(),
        &filters,
    )
    .await?;

    Ok(Json(SearchResponse {
        items: hits
            .into_iter()
            .map(|hit| SearchItemResponse {
                item: ItemResponse::from(hit.item),
                list_name: hit.list_name,
                list_kind: hit.list_kind,
                rank: hit.rank,
            })
            .collect(),
        next_cursor,
    }))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::*;

    #[test]
    fn parses_repeated_tags_priorities_and_ignores_empty_tag_and_unknown_keys() {
        let parsed = parse_search_query(Some(
            "list_kind=tasks&priority=urgent&priority=high&tag=&tag=%20%20&tag=%D0%B4%D0%BE%D0%BC&tag=%D1%81%D1%80%D0%BE%D1%87%D0%BD%D0%BE&unassigned=false&unknown=1&unknown=2&due=next_7_days&sort=priority_desc",
        ))
        .expect("query should parse");

        assert_eq!(parsed.status, StatusQuery::Open);
        assert_eq!(parsed.list_kind, Some(ListKind::Tasks));
        assert_eq!(parsed.assignee, AssigneeFilter::Any);
        assert_eq!(
            parsed.priorities,
            vec![ItemPriority::Urgent, ItemPriority::High]
        );
        assert_eq!(parsed.tags, vec!["дом".to_owned(), "срочно".to_owned()]);
        assert_eq!(parsed.due, Some(DuePreset::Next7Days));
        assert_eq!(parsed.sort, SearchSort::PriorityDesc);
        assert_eq!(parsed.limit, DEFAULT_LIMIT);
    }

    #[test]
    fn parses_unassigned_true_and_false() {
        let unassigned = parse_search_query(Some("unassigned=true")).expect("unassigned=true");
        assert_eq!(unassigned.assignee, AssigneeFilter::Unassigned);

        let uid = Uuid::now_v7();
        let with_false =
            parse_search_query(Some(&format!("unassigned=false&assignee_user_id={uid}")))
                .expect("unassigned=false is a no-op");
        assert_eq!(with_false.assignee, AssigneeFilter::User(uid));

        let invalid = parse_search_query(Some("unassigned=yes")).unwrap_err();
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn rejects_duplicate_single_keys() {
        let uid = Uuid::now_v7();
        let cases = [
            "q=a&q=b".to_owned(),
            "status=open&status=done".to_owned(),
            "list_kind=tasks&list_kind=shopping".to_owned(),
            format!("list_id={uid}&list_id={uid}"),
            format!("assignee_user_id={uid}&assignee_user_id={uid}"),
            format!("mine_for={uid}&mine_for={uid}"),
            "unassigned=false&unassigned=false".to_owned(),
            "due=today&due=tomorrow".to_owned(),
            "due_from=2026-12-01&due_from=2026-12-02".to_owned(),
            "due_to=2026-12-01&due_to=2026-12-02".to_owned(),
            "sort=default&sort=due_asc".to_owned(),
            "limit=10&limit=20".to_owned(),
            "cursor=abc&cursor=def".to_owned(),
        ];

        for query in cases {
            let err = parse_search_query(Some(&query)).unwrap_err();
            assert_eq!(
                err.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "expected 422 for duplicate query: {query}"
            );
        }
    }

    #[test]
    fn rejects_assignee_conflicts_and_invalid_enum_values() {
        let uid = Uuid::now_v7();
        let cases = [
            format!("unassigned=true&assignee_user_id={uid}"),
            format!("unassigned=true&mine_for={uid}"),
            format!("mine_for={uid}&assignee_user_id={uid}"),
            "priority=critical".to_owned(),
            "list_kind=notes".to_owned(),
            "due=yesterday".to_owned(),
            "sort=random".to_owned(),
            "status=archived".to_owned(),
            "limit=abc".to_owned(),
        ];

        for query in cases {
            let err = parse_search_query(Some(&query)).unwrap_err();
            assert_eq!(
                err.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "expected 422 for query: {query}"
            );
        }
    }
}
