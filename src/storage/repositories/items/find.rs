//! Поиск и фильтрация с параметризованным `sqlx::QueryBuilder`.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use sqlx::{FromRow, PgConnection, Postgres, QueryBuilder};
use uuid::Uuid;

use super::row::{ITEM_COLUMNS, ItemRow, hydrate_many};
use crate::domain::bulk::MAX_BULK_ITEMS;
use crate::domain::error::DomainError;
use crate::domain::models::{Item, ItemPriority, ItemStatus, ListKind};
use crate::domain::recurrence::parse_timezone;
use crate::domain::search::{
    AssigneeFilter, DuePreset, DuePresetBounds, FilterSpec, SearchCursor, SearchFilters,
    SearchSort, StatusQuery, encode_cursor,
};

/// Результат поиска.
#[derive(Debug, Clone)]
pub struct SearchHit {
    /// Элемент.
    pub item: Item,
    /// Название списка.
    pub list_name: String,
    /// Тип списка.
    pub list_kind: ListKind,
    /// Релевантность.
    pub rank: f64,
}

/// Страница отфильтрованных элементов (для Telegram UI без потолка 50).
#[derive(Debug, Clone)]
pub struct FilteredPage {
    /// Элементы текущей страницы.
    pub hits: Vec<SearchHit>,
    /// Общее число подходящих элементов.
    pub total: i64,
    /// Фактический номер страницы (0-based, с clamp при уменьшении `total`).
    pub page: u32,
}

#[derive(FromRow)]
struct SearchRow {
    id: Uuid,
    rank: f64,
    sort_due: DateTime<Utc>,
    priority: ItemPriority,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    list_name: String,
    list_kind: ListKind,
}

/// Валидированный контекст фильтрации, общий для `search`, `list_filtered_page`
/// и будущего `matching_ids` (`0025`).
struct FilterContext<'a> {
    household_id: Uuid,
    viewer_timezone: &'a str,
    viewer_tz: Tz,
    household_tz: Tz,
    now: DateTime<Utc>,
    spec: FilterSpec,
    viewer_user_id: Option<Uuid>,
    digest_mode: bool,
}

impl<'a> FilterContext<'a> {
    fn new(
        household_id: Uuid,
        viewer_timezone: &'a str,
        household_timezone: &str,
        now: DateTime<Utc>,
        spec: &FilterSpec,
        viewer_user_id: Option<Uuid>,
    ) -> Result<Self, DomainError> {
        let spec = spec.clone().normalize_and_validate()?;
        let viewer_tz = parse_timezone(viewer_timezone)?;
        let household_tz = parse_timezone(household_timezone)?;
        if spec.assignee == AssigneeFilter::Mine && viewer_user_id.is_none() {
            return Err(DomainError::Validation(
                "viewer_user_id is required for mine assignee filter".into(),
            ));
        }
        Ok(Self {
            household_id,
            viewer_timezone,
            viewer_tz,
            household_tz,
            now,
            spec,
            viewer_user_id,
            digest_mode: false,
        })
    }

    fn has_query(&self) -> bool {
        self.spec.q.is_some()
    }
}

/// Шаблон `LIKE`/`ILIKE` для поиска подстроки: экранирует метасимволы
/// (сначала `\`, затем `%` и `_`) и оборачивает текст в `%…%`.
fn like_pattern(query: &str) -> String {
    let mut pattern = String::with_capacity(query.len() + 2);
    pattern.push('%');
    for character in query.chars() {
        if matches!(character, '\\' | '%' | '_') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern.push('%');
    pattern
}

/// Добавить CTE кандидатов, если задан текстовый запрос `q`.
fn push_candidates_cte<'a>(qb: &mut QueryBuilder<'a, Postgres>, ctx: &'a FilterContext<'a>) {
    let Some(query) = ctx.spec.q.as_deref() else {
        return;
    };
    let pattern = like_pattern(query);

    qb.push(
        "WITH candidates AS (
            SELECT i.id AS id
            FROM items i
            WHERE i.household_id = ",
    )
    .push_bind(ctx.household_id)
    .push(" AND (i.title ILIKE ")
    .push_bind(pattern.clone())
    .push(" OR i.notes ILIKE ")
    .push_bind(pattern.clone())
    .push(" OR i.search_vector @@ plainto_tsquery('simple', ")
    .push_bind(query)
    .push(
        "))
            UNION
            SELECT s.item_id AS id
            FROM subtasks s
            JOIN items i ON i.id = s.item_id
            WHERE i.household_id = ",
    )
    .push_bind(ctx.household_id)
    .push(" AND s.title ILIKE ")
    .push_bind(pattern.clone())
    .push(
        "
            UNION
            SELECT it.item_id AS id
            FROM tags t
            JOIN item_tags it ON it.tag_id = t.id
            WHERE t.household_id = ",
    )
    .push_bind(ctx.household_id)
    .push(" AND t.name ILIKE ")
    .push_bind(pattern)
    .push(") ");
}

/// Предикат «событие ещё не прошло» (`event_not_past`).
fn push_event_not_past(
    qb: &mut QueryBuilder<'_, Postgres>,
    now: DateTime<Utc>,
    household_today: NaiveDate,
) {
    qb.push(
        "((i.due_at IS NOT NULL AND COALESCE(i.end_at, i.due_at + interval '1 hour') > ",
    )
    .push_bind(now)
    .push(
        ") OR (i.due_at IS NULL AND i.due_date IS NOT NULL AND COALESCE(i.end_date, i.due_date) >= ",
    )
    .push_bind(household_today)
    .push("))");
}

/// Добавить `FROM items i JOIN lists l ... WHERE ...` по валидированному `FilterSpec`.
fn push_from_and_where<'a>(qb: &mut QueryBuilder<'a, Postgres>, ctx: &'a FilterContext<'a>) {
    qb.push(" FROM items i JOIN lists l ON l.id = i.list_id");
    if ctx.has_query() {
        qb.push(" JOIN candidates c ON c.id = i.id");
    }

    qb.push(" WHERE i.household_id = ")
        .push_bind(ctx.household_id)
        .push(" AND i.deleted_at IS NULL AND l.deleted_at IS NULL AND NOT l.is_archived");

    match ctx.spec.status {
        StatusQuery::Open => {
            qb.push(" AND i.status = ").push_bind(ItemStatus::Open);
        }
        StatusQuery::Done => {
            qb.push(" AND i.status = ").push_bind(ItemStatus::Done);
        }
        StatusQuery::All => {}
    }

    if let Some(kind) = ctx.spec.list_kind {
        qb.push(" AND l.kind = ").push_bind(kind);
    }

    if let Some(list_id) = ctx.spec.list_id {
        qb.push(" AND i.list_id = ").push_bind(list_id);
    }

    match ctx.spec.assignee {
        AssigneeFilter::Any => {}
        AssigneeFilter::Mine => {
            let uid = ctx
                .viewer_user_id
                .expect("validated viewer_user_id for AssigneeFilter::Mine");
            qb.push(" AND l.kind = ")
                .push_bind(ListKind::Tasks)
                .push(" AND (i.assignee_user_id = ")
                .push_bind(uid)
                .push(" OR i.assignee_user_id IS NULL)");
        }
        AssigneeFilter::Unassigned => {
            qb.push(" AND i.assignee_user_id IS NULL");
        }
        AssigneeFilter::User(uid) => {
            qb.push(" AND i.assignee_user_id = ").push_bind(uid);
        }
    }

    if !ctx.spec.priorities.is_empty() {
        qb.push(" AND i.priority IN (");
        let mut separated = qb.separated(", ");
        for priority in &ctx.spec.priorities {
            separated.push_bind(*priority);
        }
        separated.push_unseparated(")");
    }

    for tag in &ctx.spec.tags {
        qb.push(
            " AND EXISTS (SELECT 1 FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE it.item_id = i.id AND lower(t.name) = ",
        )
        .push_bind(tag.as_str())
        .push(")");
    }

    if let Some(due_preset) = ctx.spec.due {
        let bounds = DuePresetBounds::compute(ctx.now, ctx.viewer_tz, ctx.household_tz);
        push_due_preset_where(qb, due_preset, ctx.now, bounds);
    }

    if let Some(due_from) = ctx.spec.due_from {
        qb.push(" AND COALESCE(i.due_at, (i.due_date::timestamp AT TIME ZONE ")
            .push_bind(ctx.viewer_timezone)
            .push(")) >= ")
            .push_bind(due_from);
    }

    if let Some(due_to) = ctx.spec.due_to {
        qb.push(" AND COALESCE(i.due_at, (i.due_date::timestamp AT TIME ZONE ")
            .push_bind(ctx.viewer_timezone)
            .push(")) < ")
            .push_bind(due_to);
    }

    if ctx.digest_mode {
        let household_today = ctx.now.with_timezone(&ctx.household_tz).date_naive();
        qb.push(" AND l.kind IN (")
            .push_bind(ListKind::Tasks)
            .push(", ")
            .push_bind(ListKind::Events)
            .push(") AND (l.kind <> ")
            .push_bind(ListKind::Events)
            .push(" OR ");
        push_event_not_past(qb, ctx.now, household_today);
        qb.push(")");
    }
}

fn push_due_preset_where(
    qb: &mut QueryBuilder<'_, Postgres>,
    preset: DuePreset,
    now: DateTime<Utc>,
    bounds: DuePresetBounds,
) {
    match preset {
        DuePreset::Overdue => {
            qb.push(" AND l.kind <> ")
                .push_bind(ListKind::Events)
                .push(" AND ((i.due_at IS NOT NULL AND i.due_at < ")
                .push_bind(now)
                .push(") OR (i.due_at IS NULL AND i.due_date IS NOT NULL AND i.due_date < ")
                .push_bind(bounds.today)
                .push("))");
        }
        DuePreset::Today => {
            qb.push(" AND ((l.kind <> ")
                .push_bind(ListKind::Events)
                .push(" AND ((i.due_at >= ")
                .push_bind(bounds.today_start)
                .push(" AND i.due_at < ")
                .push_bind(bounds.tomorrow_start)
                .push(") OR (i.due_at IS NULL AND i.due_date = ")
                .push_bind(bounds.today)
                .push("))) OR (l.kind = ")
                .push_bind(ListKind::Events)
                .push(" AND ");
            push_event_not_past(qb, now, bounds.household_today);
            qb.push(" AND ((i.due_at IS NOT NULL AND i.due_at < ")
                .push_bind(bounds.tomorrow_start)
                .push(") OR (i.due_at IS NULL AND i.due_date <= ")
                .push_bind(bounds.today)
                .push("))))");
        }
        DuePreset::Tomorrow => {
            qb.push(" AND ((l.kind <> ")
                .push_bind(ListKind::Events)
                .push(" AND ((i.due_at >= ")
                .push_bind(bounds.tomorrow_start)
                .push(" AND i.due_at < ")
                .push_bind(bounds.day_after_start)
                .push(") OR (i.due_at IS NULL AND i.due_date = ")
                .push_bind(bounds.tomorrow)
                .push("))) OR (l.kind = ")
                .push_bind(ListKind::Events)
                .push(" AND ");
            push_event_not_past(qb, now, bounds.household_today);
            qb.push(" AND ((i.due_at IS NOT NULL AND i.due_at < ")
                .push_bind(bounds.day_after_start)
                .push(" AND COALESCE(i.end_at, i.due_at + interval '1 hour') > ")
                .push_bind(bounds.tomorrow_start)
                .push(") OR (i.due_at IS NULL AND i.due_date <= ")
                .push_bind(bounds.tomorrow)
                .push(" AND COALESCE(i.end_date, i.due_date) >= ")
                .push_bind(bounds.tomorrow)
                .push("))))");
        }
        DuePreset::Next7Days => {
            qb.push(" AND ((l.kind <> ")
                .push_bind(ListKind::Events)
                .push(" AND ((i.due_at >= ")
                .push_bind(bounds.today_start)
                .push(" AND i.due_at < ")
                .push_bind(bounds.plus_7_start)
                .push(") OR (i.due_at IS NULL AND i.due_date >= ")
                .push_bind(bounds.today)
                .push(" AND i.due_date < ")
                .push_bind(bounds.plus_7)
                .push("))) OR (l.kind = ")
                .push_bind(ListKind::Events)
                .push(" AND ");
            push_event_not_past(qb, now, bounds.household_today);
            qb.push(" AND ((i.due_at IS NOT NULL AND i.due_at < ")
                .push_bind(bounds.plus_7_start)
                .push(") OR (i.due_at IS NULL AND i.due_date < ")
                .push_bind(bounds.plus_7)
                .push("))))");
        }
        DuePreset::NoDue => {
            qb.push(" AND i.due_at IS NULL AND i.due_date IS NULL");
        }
        DuePreset::HasDue => {
            qb.push(" AND (i.due_at IS NOT NULL OR i.due_date IS NOT NULL)");
        }
    }
}

/// Добавить проекцию `SELECT ... FROM (...) matched` с ранжированием и `sort_due`.
fn push_matched_subquery<'a>(qb: &mut QueryBuilder<'a, Postgres>, ctx: &'a FilterContext<'a>) {
    qb.push(
        "SELECT id, rank, sort_due, priority, created_at, updated_at, list_name, list_kind
         FROM (
             SELECT i.id AS id, ",
    );
    match ctx.spec.q.as_deref() {
        Some(query) => {
            qb.push("(COALESCE(ts_rank(i.search_vector, plainto_tsquery('simple', ")
                .push_bind(query)
                .push(")), 0) + CASE WHEN strpos(lower(i.title), lower(")
                .push_bind(query)
                .push(")) > 0 THEN 1.0 ELSE 0.0 END)::float8 AS rank");
        }
        None => {
            qb.push("0.0::float8 AS rank");
        }
    }
    qb.push(", COALESCE(i.due_at, (i.due_date::timestamp AT TIME ZONE ")
        .push_bind(ctx.viewer_timezone)
        .push(
            "), '9999-12-31 00:00:00+00'::timestamptz) AS sort_due,
             i.priority AS priority,
             i.created_at AS created_at,
             i.updated_at AS updated_at,
             l.name AS list_name,
             l.kind AS list_kind",
        );
    push_from_and_where(qb, ctx);
    qb.push(") matched");
}

fn push_cursor_where(
    qb: &mut QueryBuilder<'_, Postgres>,
    sort: SearchSort,
    has_query: bool,
    cursor: &SearchCursor,
) -> Result<(), DomainError> {
    match (sort, has_query) {
        (SearchSort::Default, true) => {
            let due = cursor
                .due
                .ok_or_else(|| DomainError::Validation("incomplete search cursor".into()))?;
            qb.push(" WHERE (rank < ")
                .push_bind(cursor.rank)
                .push(" OR (rank = ")
                .push_bind(cursor.rank)
                .push(" AND (sort_due > ")
                .push_bind(due)
                .push(" OR (sort_due = ")
                .push_bind(due)
                .push(" AND id > ")
                .push_bind(cursor.id)
                .push("))))");
        }
        (SearchSort::Default, false) => {
            let due = cursor
                .due
                .ok_or_else(|| DomainError::Validation("incomplete search cursor".into()))?;
            qb.push(" WHERE (sort_due > ")
                .push_bind(due)
                .push(" OR (sort_due = ")
                .push_bind(due)
                .push(" AND id > ")
                .push_bind(cursor.id)
                .push("))");
        }
        (SearchSort::DueAsc, _) => {
            let due = cursor
                .due
                .ok_or_else(|| DomainError::Validation("incomplete search cursor".into()))?;
            let priority = cursor
                .priority
                .ok_or_else(|| DomainError::Validation("incomplete search cursor".into()))?;
            qb.push(" WHERE (sort_due > ")
                .push_bind(due)
                .push(" OR (sort_due = ")
                .push_bind(due)
                .push(" AND (priority < ")
                .push_bind(priority)
                .push(" OR (priority = ")
                .push_bind(priority)
                .push(" AND id > ")
                .push_bind(cursor.id)
                .push("))))");
        }
        (SearchSort::PriorityDesc, _) => {
            let due = cursor
                .due
                .ok_or_else(|| DomainError::Validation("incomplete search cursor".into()))?;
            let priority = cursor
                .priority
                .ok_or_else(|| DomainError::Validation("incomplete search cursor".into()))?;
            qb.push(" WHERE (priority < ")
                .push_bind(priority)
                .push(" OR (priority = ")
                .push_bind(priority)
                .push(" AND (sort_due > ")
                .push_bind(due)
                .push(" OR (sort_due = ")
                .push_bind(due)
                .push(" AND id > ")
                .push_bind(cursor.id)
                .push("))))");
        }
        (SearchSort::CreatedDesc, _) => {
            let created_at = cursor
                .created_at
                .ok_or_else(|| DomainError::Validation("incomplete search cursor".into()))?;
            qb.push(" WHERE (created_at < ")
                .push_bind(created_at)
                .push(" OR (created_at = ")
                .push_bind(created_at)
                .push(" AND id < ")
                .push_bind(cursor.id)
                .push("))");
        }
        (SearchSort::UpdatedDesc, _) => {
            let updated_at = cursor
                .updated_at
                .ok_or_else(|| DomainError::Validation("incomplete search cursor".into()))?;
            qb.push(" WHERE (updated_at < ")
                .push_bind(updated_at)
                .push(" OR (updated_at = ")
                .push_bind(updated_at)
                .push(" AND id < ")
                .push_bind(cursor.id)
                .push("))");
        }
    }
    Ok(())
}

fn push_order_by(qb: &mut QueryBuilder<'_, Postgres>, sort: SearchSort, has_query: bool) {
    let clause = match (sort, has_query) {
        (SearchSort::Default, true) => " ORDER BY rank DESC, sort_due ASC, id ASC",
        (SearchSort::Default, false) => " ORDER BY sort_due ASC, id ASC",
        (SearchSort::DueAsc, _) => " ORDER BY sort_due ASC, priority DESC, id ASC",
        (SearchSort::PriorityDesc, _) => " ORDER BY priority DESC, sort_due ASC, id ASC",
        (SearchSort::CreatedDesc, _) => " ORDER BY created_at DESC, id DESC",
        (SearchSort::UpdatedDesc, _) => " ORDER BY updated_at DESC, id DESC",
    };
    qb.push(clause);
}

fn build_cursor(sort: SearchSort, has_query: bool, row: &SearchRow) -> SearchCursor {
    match sort {
        SearchSort::Default => SearchCursor {
            sort,
            has_query: Some(has_query),
            rank: row.rank,
            due: Some(row.sort_due),
            priority: None,
            created_at: None,
            updated_at: None,
            id: row.id,
        },
        SearchSort::DueAsc | SearchSort::PriorityDesc => SearchCursor {
            sort,
            has_query: Some(has_query),
            rank: 0.0,
            due: Some(row.sort_due),
            priority: Some(row.priority),
            created_at: None,
            updated_at: None,
            id: row.id,
        },
        SearchSort::CreatedDesc => SearchCursor {
            sort,
            has_query: Some(has_query),
            rank: 0.0,
            due: None,
            priority: None,
            created_at: Some(row.created_at),
            updated_at: None,
            id: row.id,
        },
        SearchSort::UpdatedDesc => SearchCursor {
            sort,
            has_query: Some(has_query),
            rank: 0.0,
            due: None,
            priority: None,
            created_at: None,
            updated_at: Some(row.updated_at),
            id: row.id,
        },
    }
}

async fn hydrate_hits(
    conn: &mut PgConnection,
    household_id: Uuid,
    rows: Vec<SearchRow>,
) -> Result<Vec<SearchHit>, DomainError> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    let item_rows = sqlx::query_as::<_, ItemRow>(&format!(
        "SELECT {ITEM_COLUMNS} FROM items i
         WHERE i.household_id = $1 AND i.id = ANY($2) AND i.deleted_at IS NULL"
    ))
    .bind(household_id)
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;

    let mut found: HashMap<Uuid, Item> = hydrate_many(conn, item_rows)
        .await?
        .into_iter()
        .map(|item| (item.id, item))
        .collect();

    let mut hits = Vec::with_capacity(rows.len());
    for row in rows {
        // Элемент мог быть удалён между выборкой страницы и загрузкой.
        let Some(item) = found.remove(&row.id) else {
            continue;
        };
        hits.push(SearchHit {
            item,
            list_name: row.list_name,
            list_kind: row.list_kind,
            rank: row.rank,
        });
    }
    Ok(hits)
}

/// Поиск с курсорной пагинацией.
pub async fn search(
    conn: &mut PgConnection,
    household_id: Uuid,
    viewer_timezone: &str,
    household_timezone: &str,
    now: DateTime<Utc>,
    filters: &SearchFilters,
) -> Result<(Vec<SearchHit>, Option<String>), DomainError> {
    filters.validate()?;
    let ctx = FilterContext::new(
        household_id,
        viewer_timezone,
        household_timezone,
        now,
        &filters.spec,
        filters.viewer_user_id,
    )?;

    if let Some(cursor) = &filters.cursor {
        cursor.validate_for(ctx.spec.sort, ctx.has_query())?;
    }

    let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new("");
    push_candidates_cte(&mut qb, &ctx);
    push_matched_subquery(&mut qb, &ctx);
    if let Some(cursor) = &filters.cursor {
        push_cursor_where(&mut qb, ctx.spec.sort, ctx.has_query(), cursor)?;
    }
    push_order_by(&mut qb, ctx.spec.sort, ctx.has_query());
    qb.push(" LIMIT ").push_bind(filters.limit);

    let rows = qb
        .build_query_as::<SearchRow>()
        .fetch_all(&mut *conn)
        .await?;

    let next_cursor = if i64::try_from(rows.len()).unwrap_or(0) >= filters.limit {
        rows.last()
            .map(|row| encode_cursor(&build_cursor(ctx.spec.sort, ctx.has_query(), row)))
            .transpose()?
    } else {
        None
    };

    let hits = hydrate_hits(conn, household_id, rows).await?;

    Ok((hits, next_cursor))
}

/// Страница отфильтрованных элементов с общим счётчиком и clamp страницы.
#[allow(clippy::too_many_arguments)]
pub async fn list_filtered_page(
    conn: &mut PgConnection,
    household_id: Uuid,
    viewer_timezone: &str,
    household_timezone: &str,
    now: DateTime<Utc>,
    spec: &FilterSpec,
    viewer_user_id: Option<Uuid>,
    page: u32,
    page_size: u32,
) -> Result<FilteredPage, DomainError> {
    if page_size == 0 {
        return Err(DomainError::Validation(
            "page_size must be at least 1".into(),
        ));
    }

    let ctx = FilterContext::new(
        household_id,
        viewer_timezone,
        household_timezone,
        now,
        spec,
        viewer_user_id,
    )?;

    let mut count_qb: QueryBuilder<'_, Postgres> = QueryBuilder::new("");
    push_candidates_cte(&mut count_qb, &ctx);
    count_qb.push("SELECT COUNT(*)::bigint");
    push_from_and_where(&mut count_qb, &ctx);
    let total: i64 = count_qb.build_query_scalar().fetch_one(&mut *conn).await?;

    if total <= 0 {
        return Ok(FilteredPage {
            hits: Vec::new(),
            total: 0,
            page: 0,
        });
    }

    let page_size_i64 = i64::from(page_size);
    let max_page = u32::try_from((total - 1) / page_size_i64).unwrap_or(u32::MAX);
    let clamped_page = page.min(max_page);
    let offset = i64::from(clamped_page) * page_size_i64;

    let mut page_qb: QueryBuilder<'_, Postgres> = QueryBuilder::new("");
    push_candidates_cte(&mut page_qb, &ctx);
    push_matched_subquery(&mut page_qb, &ctx);
    push_order_by(&mut page_qb, ctx.spec.sort, ctx.has_query());
    page_qb
        .push(" LIMIT ")
        .push_bind(page_size_i64)
        .push(" OFFSET ")
        .push_bind(offset);

    let rows = page_qb
        .build_query_as::<SearchRow>()
        .fetch_all(&mut *conn)
        .await?;
    let hits = hydrate_hits(conn, household_id, rows).await?;

    Ok(FilteredPage {
        hits,
        total,
        page: clamped_page,
    })
}

/// Идентификаторы элементов, подходящих под фильтр, в порядке `i.id ASC`.
///
/// Отклоняет выборку ошибкой [`DomainError::Validation`], если подходящих
/// элементов больше `limit` (или `limit` вне `1..=MAX_BULK_ITEMS`).
#[allow(clippy::too_many_arguments)]
pub async fn matching_ids(
    conn: &mut PgConnection,
    household_id: Uuid,
    viewer_timezone: &str,
    household_timezone: &str,
    now: DateTime<Utc>,
    spec: &FilterSpec,
    viewer_user_id: Option<Uuid>,
    limit: usize,
) -> Result<Vec<Uuid>, DomainError> {
    if limit == 0 || limit > MAX_BULK_ITEMS {
        return Err(DomainError::Validation(format!(
            "limit must be between 1 and {MAX_BULK_ITEMS}"
        )));
    }

    let ctx = FilterContext::new(
        household_id,
        viewer_timezone,
        household_timezone,
        now,
        spec,
        viewer_user_id,
    )?;

    let fetch_limit = i64::try_from(limit + 1).expect("limit + 1 fits in i64");
    let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new("");
    push_candidates_cte(&mut qb, &ctx);
    qb.push("SELECT i.id");
    push_from_and_where(&mut qb, &ctx);
    qb.push(" ORDER BY i.id ASC LIMIT ").push_bind(fetch_limit);

    let ids: Vec<Uuid> = qb.build_query_scalar().fetch_all(&mut *conn).await?;
    if ids.len() > limit {
        return Err(DomainError::Validation(format!(
            "too many matching items; narrow the filter to at most {limit} items"
        )));
    }

    Ok(ids)
}

/// Проверить совместимость `FilterSpec` со сводкой без обращения к БД.
///
/// Несовместимы виды со статусом `Done` или явным `list_kind` покупок/чек-листа.
pub fn is_digest_compatible_filter(spec: &FilterSpec) -> bool {
    spec.status != StatusQuery::Done
        && !matches!(
            spec.list_kind,
            Some(ListKind::Shopping | ListKind::Checklist)
        )
}

/// Проверить совместимость `FilterSpec` со сводкой с проверкой типа списка
/// по `spec.list_id` в БД.
pub async fn is_digest_compatible_view(
    conn: &mut PgConnection,
    household_id: Uuid,
    spec: &FilterSpec,
) -> Result<bool, DomainError> {
    if !is_digest_compatible_filter(spec) {
        return Ok(false);
    }
    if let Some(list_id) = spec.list_id {
        let kind: Option<ListKind> = sqlx::query_scalar(
            "SELECT kind FROM lists
             WHERE id = $1 AND household_id = $2 AND deleted_at IS NULL",
        )
        .bind(list_id)
        .bind(household_id)
        .fetch_optional(&mut *conn)
        .await?;
        if matches!(kind, Some(ListKind::Shopping | ListKind::Checklist)) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Убедиться, что `FilterSpec` вида совместим со сводкой; иначе вернуть `422`.
pub async fn ensure_digest_compatible_view(
    conn: &mut PgConnection,
    household_id: Uuid,
    spec: &FilterSpec,
) -> Result<(), DomainError> {
    if !is_digest_compatible_view(conn, household_id, spec).await? {
        return Err(DomainError::Validation(
            "saved view filter is not compatible with digest".into(),
        ));
    }
    Ok(())
}

/// Полная выборка открытых задач и непрошедших событий для сводки по
/// сохранённому виду (без `LIMIT 20`, с сохранением `spec.sort`).
#[allow(clippy::too_many_arguments)]
pub async fn list_for_digest_view(
    conn: &mut PgConnection,
    household_id: Uuid,
    viewer_timezone: &str,
    household_timezone: &str,
    now: DateTime<Utc>,
    spec: &FilterSpec,
    viewer_user_id: Option<Uuid>,
) -> Result<Vec<SearchHit>, DomainError> {
    ensure_digest_compatible_view(conn, household_id, spec).await?;

    let mut effective_spec = spec.clone();
    effective_spec.status = StatusQuery::Open;

    let mut ctx = FilterContext::new(
        household_id,
        viewer_timezone,
        household_timezone,
        now,
        &effective_spec,
        viewer_user_id,
    )?;
    ctx.digest_mode = true;

    let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new("");
    push_candidates_cte(&mut qb, &ctx);
    push_matched_subquery(&mut qb, &ctx);
    push_order_by(&mut qb, ctx.spec.sort, ctx.has_query());

    let rows = qb
        .build_query_as::<SearchRow>()
        .fetch_all(&mut *conn)
        .await?;
    hydrate_hits(conn, household_id, rows).await
}

#[cfg(test)]
mod tests {
    use super::like_pattern;

    #[test]
    fn like_pattern_wraps_plain_text() {
        assert_eq!(like_pattern("молоко"), "%молоко%");
    }

    #[test]
    fn like_pattern_escapes_backslash_percent_and_underscore() {
        // `a\%_b`: `\` → `\\`, `%` → `\%`, `_` → `\_`.
        assert_eq!(like_pattern(r"a\%_b"), r"%a\\\%\_b%");
        assert_eq!(like_pattern(r"C:\tmp"), r"%C:\\tmp%");
    }
}
