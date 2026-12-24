//! Интеграционные тесты поиска.

use crate::support;

use std::collections::HashSet;
use std::sync::Arc;

use axum::Router;
use axum::http::{Method, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use serde_json::{Value, json};
use support::TestHousehold;
use support::telegram::{Harness, buttons};
use tasklerq::domain::error::DomainError;
use tasklerq::domain::models::{Actor, ItemPriority, ListKind, UserRole};
use tasklerq::domain::search::{
    AssigneeFilter, DuePreset, FilterSpec, SearchFilters, SearchSort, StatusQuery, decode_cursor,
};
use tasklerq::http::router::{AppState, build_router};
use tasklerq::security_audit::Audit;
use tasklerq::storage::repositories::{items, lists};
use uuid::Uuid;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_matches_title_notes_tags_and_subtasks() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;

    let mut milk = support::new_item(household.tasks_list_id, "Купить молоко");
    milk.tags = vec!["Дом".into()];
    milk.subtasks = vec![support::subtask("Найти скидку")];
    let milk = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        milk,
    )
    .await;

    let mut call = support::new_item(household.tasks_list_id, "Позвонить маме");
    call.notes = Some("Спросить про молоко".into());
    let call = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        call,
    )
    .await;

    let mut clean = support::new_item(household.tasks_list_id, "Убраться на кухне");
    clean.subtasks = vec![support::subtask("Вытереть молоко со стола")];
    let clean = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        clean,
    )
    .await;

    let unrelated = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Полить цветы"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let filters = SearchFilters {
        spec: FilterSpec {
            q: Some("молоко".into()),
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("search by text");
    let ids: HashSet<Uuid> = hits.iter().map(|hit| hit.item.id).collect();
    assert_eq!(ids, HashSet::from([milk.id, call.id, clean.id]));
    assert!(!ids.contains(&unrelated.id));
    assert!(
        hits.iter()
            .all(|hit| hit.list_name == "Задачи" && hit.list_kind == ListKind::Tasks)
    );

    let filters = SearchFilters {
        spec: FilterSpec {
            q: Some("скидку".into()),
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("search by subtask");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![milk.id]
    );

    let filters = SearchFilters {
        spec: FilterSpec {
            tags: vec!["дом".into()],
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("search by tag");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![milk.id]
    );
    assert_eq!(hits[0].item.tags[0].name, "дом");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_filters_status_list_assignee_and_due_range() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;

    let mut timed = support::new_item(household.tasks_list_id, "Встреча");
    timed.due_at = Some(Utc::now() + Duration::days(2));
    let timed = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        timed,
    )
    .await;

    let mut assigned = support::new_item(household.shopping_list_id, "Купить сыр");
    assigned.assignee_user_id = Some(household.member_id);
    // Дата в часовом поясе household: иначе с 00:00 до 03:00 MSK UTC-дата
    // отстаёт на день, и срок выпадает из диапазона `due_from`.
    let moscow = tasklerq::domain::recurrence::parse_timezone("Europe/Moscow").expect("timezone");
    assigned.due_date = Some(Utc::now().with_timezone(&moscow).date_naive());
    let assigned = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &household.owner(),
        assigned,
    )
    .await;

    let done = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Старое дело"),
    )
    .await;

    // 0018-shared-tasks 2.1: общая задача не входит в буквальный фильтр
    // по исполнителю.
    let shared = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Общая без исполнителя"),
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");
    items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        done.id,
        None,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("complete");

    support::create_item(
        &db.pool,
        &foreign,
        foreign.tasks_list_id,
        &foreign.owner(),
        support::new_item(foreign.tasks_list_id, "Встреча"),
    )
    .await;

    let by_list = SearchFilters {
        spec: FilterSpec {
            list_id: Some(household.shopping_list_id),
            status: StatusQuery::All,
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &by_list,
    )
    .await
    .expect("filter by list");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![assigned.id]
    );

    let by_assignee = SearchFilters {
        spec: FilterSpec {
            assignee: AssigneeFilter::User(household.member_id),
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &by_assignee,
    )
    .await
    .expect("filter by assignee");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![assigned.id],
        "the literal assignee filter must not include the shared task {}",
        shared.id
    );

    let open_only = SearchFilters::default();
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &open_only,
    )
    .await
    .expect("open only");
    assert!(!hits.iter().any(|hit| hit.item.id == done.id));

    let all_status = SearchFilters {
        spec: FilterSpec {
            status: StatusQuery::All,
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &all_status,
    )
    .await
    .expect("all statuses");
    assert!(hits.iter().any(|hit| hit.item.id == done.id));
    assert!(
        hits.iter()
            .all(|hit| hit.item.household_id == household.household_id)
    );

    let done_only = SearchFilters {
        spec: FilterSpec {
            status: StatusQuery::Done,
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &done_only,
    )
    .await
    .expect("done only");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![done.id]
    );

    let due_range = SearchFilters {
        spec: FilterSpec {
            due_from: Some(Utc::now() - Duration::days(1)),
            due_to: Some(Utc::now() + Duration::days(3)),
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &due_range,
    )
    .await
    .expect("due range");
    let ids: HashSet<Uuid> = hits.iter().map(|hit| hit.item.id).collect();
    assert!(ids.contains(&timed.id));
    assert!(ids.contains(&assigned.id));
    assert!(!ids.contains(&done.id));

    let invalid = SearchFilters {
        limit: 0,
        ..SearchFilters::default()
    };
    assert!(matches!(
        items::search(
            &mut conn,
            household.household_id,
            "Europe/Moscow",
            "Europe/Moscow",
            Utc::now(),
            &invalid,
        )
        .await,
        Err(DomainError::Validation(_))
    ));
}

// 0018-shared-tasks 2.1: «мои задачи» участника — назначенные ему и общие,
// только в списках вида `tasks`; чужие и элементы покупок/событий не входят.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_mine_for_returns_own_and_shared_tasks_only() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner = household.owner();

    let mut mine = support::new_item(household.tasks_list_id, "Моя задача");
    mine.assignee_user_id = Some(household.member_id);
    let mine =
        support::create_item(&db.pool, &household, household.tasks_list_id, &owner, mine).await;

    let shared = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        support::new_item(household.tasks_list_id, "Общая задача"),
    )
    .await;

    let mut foreign = support::new_item(household.tasks_list_id, "Чужая задача");
    foreign.assignee_user_id = Some(household.owner_id);
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        foreign,
    )
    .await;

    // Элементы покупок и событий без исполнителя не должны вытеснять задачи.
    support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &owner,
        support::new_item(household.shopping_list_id, "Общая покупка"),
    )
    .await;
    let mut own_purchase = support::new_item(household.shopping_list_id, "Моя покупка");
    own_purchase.assignee_user_id = Some(household.member_id);
    support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &owner,
        own_purchase,
    )
    .await;
    let mut event = support::new_item(household.events_list_id, "Общее событие");
    event.due_at = Some(Utc::now() + Duration::days(1));
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        event,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let filters = SearchFilters {
        spec: FilterSpec {
            assignee: AssigneeFilter::Mine,
            ..FilterSpec::default()
        },
        viewer_user_id: Some(household.member_id),
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("mine_for search");
    let ids: HashSet<Uuid> = hits.iter().map(|hit| hit.item.id).collect();
    assert_eq!(
        ids,
        HashSet::from([mine.id, shared.id]),
        "mine_for must return own and shared tasks only"
    );

    // Курсор с заданным mine_for: сдвинутые привязки не ломают пагинацию.
    let mut filters = SearchFilters {
        spec: FilterSpec {
            assignee: AssigneeFilter::Mine,
            ..FilterSpec::default()
        },
        viewer_user_id: Some(household.member_id),
        limit: 1,
        ..SearchFilters::default()
    };
    let (first, next) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("first page");
    assert_eq!(first.len(), 1);
    filters.cursor = Some(decode_cursor(&next.expect("next cursor")).expect("cursor decodes"));
    let (second, next) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("second page");
    assert_eq!(second.len(), 1);
    assert_eq!(
        HashSet::from([first[0].item.id, second[0].item.id]),
        HashSet::from([mine.id, shared.id]),
        "pages must not repeat or lose tasks"
    );
    // Полная страница всегда отдаёт курсор; следующая за ней — пустая.
    filters.cursor = Some(decode_cursor(&next.expect("next cursor")).expect("cursor decodes"));
    let (third, next) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("third page");
    assert!(third.is_empty());
    assert!(next.is_none());

    // Текстовый запрос (ветка с CTE кандидатов) вместе с mine_for: под запрос
    // подходят своя, общая и чужая задачи, но выдача оставляет только свои и
    // общие.
    let with_q = SearchFilters {
        spec: FilterSpec {
            q: Some("задача".into()),
            assignee: AssigneeFilter::Mine,
            ..FilterSpec::default()
        },
        viewer_user_id: Some(household.member_id),
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &with_q,
    )
    .await
    .expect("mine_for search with a query");
    let ids: HashSet<Uuid> = hits.iter().map(|hit| hit.item.id).collect();
    assert_eq!(
        ids,
        HashSet::from([mine.id, shared.id]),
        "mine_for with a text query must keep own and shared tasks only"
    );

    // Курсор в ветке с запросом: страницы не повторяют и не теряют задачи.
    let mut with_q = SearchFilters {
        spec: FilterSpec {
            q: Some("задача".into()),
            assignee: AssigneeFilter::Mine,
            ..FilterSpec::default()
        },
        viewer_user_id: Some(household.member_id),
        limit: 1,
        ..SearchFilters::default()
    };
    let (first, next) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &with_q,
    )
    .await
    .expect("first page with a query");
    assert_eq!(first.len(), 1);
    with_q.cursor = Some(decode_cursor(&next.expect("next cursor")).expect("cursor decodes"));
    let (second, next) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &with_q,
    )
    .await
    .expect("second page with a query");
    assert_eq!(second.len(), 1);
    assert_eq!(
        HashSet::from([first[0].item.id, second[0].item.id]),
        HashSet::from([mine.id, shared.id]),
        "pages with a query must not repeat or lose tasks"
    );
    with_q.cursor = Some(decode_cursor(&next.expect("next cursor")).expect("cursor decodes"));
    let (third, next) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &with_q,
    )
    .await
    .expect("third page with a query");
    assert!(third.is_empty());
    assert!(next.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_cursor_is_stable_and_skips_archived_lists() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;

    let mut created = Vec::new();
    for _ in 0..5 {
        created.push(
            support::create_item(
                &db.pool,
                &household,
                household.tasks_list_id,
                &household.owner(),
                support::new_item(household.tasks_list_id, "Одинаковый заголовок"),
            )
            .await
            .id,
        );
    }

    let mut conn = db.pool.acquire().await.expect("connection");
    let mut filters = SearchFilters {
        limit: 2,
        ..SearchFilters::default()
    };
    let mut seen = Vec::new();
    let mut extra_id = None;
    // Предохранитель: сломанный курсор не должен зацикливать тест.
    let max_pages = created.len() + 3;
    for page in 0.. {
        assert!(page < max_pages, "pagination did not terminate");
        let (hits, next) = items::search(
            &mut conn,
            household.household_id,
            "Europe/Moscow",
            "Europe/Moscow",
            Utc::now(),
            &filters,
        )
        .await
        .expect("search page");
        seen.extend(hits.iter().map(|hit| hit.item.id));
        if extra_id.is_none() {
            // Новая задача, созданная между страницами, не должна приводить к
            // повторному показу уже просмотренных записей.
            extra_id = Some(
                support::create_item(
                    &db.pool,
                    &household,
                    household.tasks_list_id,
                    &household.owner(),
                    support::new_item(household.tasks_list_id, "Одинаковый заголовок"),
                )
                .await
                .id,
            );
        }
        match next {
            Some(cursor) => {
                filters.cursor = Some(decode_cursor(&cursor).expect("cursor decodes"));
            }
            None => break,
        }
    }
    assert_eq!(seen.len(), created.len() + 1);
    assert_eq!(
        seen.iter().copied().collect::<HashSet<_>>().len(),
        created.len() + 1
    );
    assert!(created.iter().all(|id| seen.contains(id)));
    assert!(seen.contains(&extra_id.expect("extra item")));

    let mut conn = db.pool.acquire().await.expect("connection");
    let archived_list = tasklerq::storage::repositories::lists::create(
        &mut conn,
        household.household_id,
        ListKind::Checklist,
        "Архив",
        Utc::now(),
    )
    .await
    .expect("list");
    let hidden = support::create_item(
        &db.pool,
        &household,
        archived_list.id,
        &household.owner(),
        support::new_item(archived_list.id, "Скрытая задача"),
    )
    .await;
    sqlx::query("UPDATE lists SET is_archived = true WHERE id = $1")
        .bind(archived_list.id)
        .execute(&mut *conn)
        .await
        .expect("archive list");

    let filters = SearchFilters {
        spec: FilterSpec {
            q: Some("Скрытая".into()),
            status: StatusQuery::All,
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("archived list excluded");
    assert!(!hits.iter().any(|hit| hit.item.id == hidden.id));

    let deleted = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Удалённый текст"),
    )
    .await;
    items::soft_delete(
        &mut conn,
        household.household_id,
        &household.owner(),
        deleted.id,
        Utc::now(),
    )
    .await
    .expect("delete item");

    let filters = SearchFilters {
        spec: FilterSpec {
            q: Some("Удалённый".into()),
            status: StatusQuery::All,
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("deleted item excluded");
    assert!(hits.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn due_upper_bound_is_exclusive_at_local_midnight() {
    use chrono::TimeZone;
    use tasklerq::domain::recurrence::parse_timezone;
    use tasklerq::domain::search::{DueBound, parse_due_bound};

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let timezone = parse_timezone("Europe/Moscow").expect("timezone");

    // Вседневная задача 3 ноября хранится как 3 ноября 00:00 по локальному
    // времени, то есть ровно на исключающей границе диапазона «2 ноября».
    let mut all_day = support::new_item(household.tasks_list_id, "Вседневная 3 ноября");
    all_day.due_date = chrono::NaiveDate::from_ymd_opt(2026, 11, 3);
    // 2026-11-02T21:00Z — тоже 3 ноября 00:00 MSK.
    let mut timed = support::new_item(household.tasks_list_id, "Ровно полночь 3 ноября");
    timed.due_at = Some(chrono::Utc.with_ymd_and_hms(2026, 11, 2, 21, 0, 0).unwrap());
    // Последняя секунда 2 ноября остаётся внутри диапазона.
    let mut last_second = support::new_item(household.tasks_list_id, "Последняя секунда 2 ноября");
    last_second.due_at = Some(
        chrono::Utc
            .with_ymd_and_hms(2026, 11, 2, 20, 59, 59)
            .unwrap(),
    );
    for item in [all_day, timed, last_second] {
        support::create_item(
            &db.pool,
            &household,
            household.tasks_list_id,
            &household.owner(),
            item,
        )
        .await;
    }

    let mut conn = db.pool.acquire().await.expect("connection");
    let search = |from: &'static str, to: &'static str| {
        let filters = SearchFilters {
            spec: FilterSpec {
                due_from: parse_due_bound(Some(from), DueBound::From, timezone).expect("from"),
                due_to: parse_due_bound(Some(to), DueBound::To, timezone).expect("to"),
                ..FilterSpec::default()
            },
            ..SearchFilters::default()
        };
        (filters, household.household_id)
    };

    let (filters, household_id) = search("2026-11-02", "2026-11-02");
    let (hits, _) = items::search(
        &mut conn,
        household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("search");
    let titles: Vec<_> = hits.iter().map(|hit| hit.item.title.as_str()).collect();
    assert_eq!(titles, ["Последняя секунда 2 ноября"]);

    let (filters, household_id) = search("2026-11-03", "2026-11-03");
    let (hits, _) = items::search(
        &mut conn,
        household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("search");
    assert_eq!(hits.len(), 2, "both items due on 3 November are found");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_treats_sql_and_like_syntax_as_plain_text() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let mut created = Vec::new();
    for title in [
        "Скидка 100% сегодня",
        "Файл a_b",
        "Путь C:\\tmp",
        "Обычная задача",
    ] {
        created.push(
            support::create_item(
                &db.pool,
                &household,
                household.tasks_list_id,
                &actor,
                support::new_item(household.tasks_list_id, title),
            )
            .await,
        );
    }
    let mut conn = db.pool.acquire().await.expect("connection");

    for query in ["'; DROP TABLE items; --", "%", "_", "\\"] {
        let filters = SearchFilters {
            spec: FilterSpec {
                q: Some(query.into()),
                ..FilterSpec::default()
            },
            ..SearchFilters::default()
        };
        let result = items::search(
            &mut conn,
            household.household_id,
            "Europe/Moscow",
            "Europe/Moscow",
            Utc::now(),
            &filters,
        )
        .await
        .unwrap_or_else(|error| panic!("search `{query}` failed: {error}"));
        let ids: HashSet<Uuid> = result.0.iter().map(|hit| hit.item.id).collect();
        let expected = match query {
            "%" => HashSet::from([created[0].id]),
            "_" => HashSet::from([created[1].id]),
            "\\" => HashSet::from([created[2].id]),
            _ => HashSet::new(),
        };
        assert_eq!(ids, expected, "query `{query}` must be treated as text");
    }

    // Таблица не изменилась: все элементы на месте после «инъекции».
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("items table must still exist");
    assert_eq!(count, 4);
}

/// `\`, `%` и `_` в запросе ищутся буквально, а не как шаблон `LIKE`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_escapes_like_metacharacters() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let query = r"alpha\%_beta";

    let by_title = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        support::new_item(household.tasks_list_id, r"Задача alpha\%_beta в названии"),
    )
    .await;

    let mut notes = support::new_item(household.tasks_list_id, "Задача с описанием");
    notes.notes = Some(r"Описание alpha\%_beta внутри".into());
    let by_notes =
        support::create_item(&db.pool, &household, household.tasks_list_id, &actor, notes).await;

    let mut tagged = support::new_item(household.tasks_list_id, "Задача с тегом");
    tagged.tags = vec![query.into()];
    let by_tag = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        tagged,
    )
    .await;

    let mut subtasked = support::new_item(household.tasks_list_id, "Задача с подзадачей");
    subtasked.subtasks = vec![support::subtask(r"Подзадача alpha\%_beta")];
    let by_subtask = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        subtasked,
    )
    .await;

    // Приманки совпали бы, если не экранировать `\` и `%` (шаблон `\\%`
    // означает «литеральный `\` и любой хвост») или `_` (шаблон `_` — любой
    // один символ).
    let backslash_decoy = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        support::new_item(household.tasks_list_id, r"Приманка alpha\zz_betax"),
    )
    .await;
    let underscore_decoy = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        support::new_item(household.tasks_list_id, r"Приманка alpha\%xbeta"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let filters = SearchFilters {
        spec: FilterSpec {
            q: Some(query.into()),
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("search with like metacharacters");
    let ids: HashSet<Uuid> = hits.iter().map(|hit| hit.item.id).collect();
    assert_eq!(
        ids,
        HashSet::from([by_title.id, by_notes.id, by_tag.id, by_subtask.id]),
        "the query must be a literal substring, not a LIKE pattern"
    );
    assert!(!ids.contains(&backslash_decoy.id));
    assert!(!ids.contains(&underscore_decoy.id));
}

// 0009-events 8.4: событие находится по названию.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_finds_an_event_by_title() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;

    let mut event = support::new_item(household.events_list_id, "Родительское собрание");
    event.due_at = Some(Utc::now() + Duration::days(1));
    let event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        event,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let filters = SearchFilters {
        spec: FilterSpec {
            q: Some("собрание".into()),
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &filters,
    )
    .await
    .expect("search by event title");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![event.id]
    );
    assert_eq!(hits[0].list_kind, ListKind::Events);
}

// 0009-events 8.4 / 0024 5.1: строка события в результатах поиска без отметки выполнения и без количества.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_row_in_search_results_has_no_completion_mark() {
    let db = support::db().await;
    let telegram_id = support::next_telegram_id();
    let mut bot = Harness::new(&db.pool, telegram_id);
    bot.text("/start").await;
    bot.text("Семья").await;
    bot.press("Москва").await;
    bot.press("меню").await;
    let household = telegram_household(&db.pool, telegram_id).await;
    let actor = Actor::user(household.owner_id, UserRole::Owner);

    let mut event = support::new_item(household.events_list_id, "Родительское собрание");
    event.due_at = Some(Utc::now() + Duration::days(1));
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &actor,
        event,
    )
    .await;

    // Для контраста: покупка с количеством получает суффикс количества в строке поиска.
    let mut shopping = support::new_item(household.shopping_list_id, "Чай на собрание");
    shopping.quantity = Some(2.0);
    shopping.unit = Some("шт".into());
    support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        shopping,
    )
    .await;

    bot.press("Поиск").await;
    bot.text("собрание").await;
    let all_labels: Vec<String> = buttons(&bot.screen())
        .into_iter()
        .map(|(label, _)| label)
        .collect();
    let event_labels: Vec<String> = all_labels
        .iter()
        .filter(|label| label.contains("Родительское собрание"))
        .cloned()
        .collect();
    assert_eq!(
        event_labels,
        vec!["Родительское собрание · Календарь".to_owned()],
        "an event row must not carry completion mark or quantity: {event_labels:?}"
    );
    assert!(
        all_labels
            .iter()
            .any(|label| label == "Чай на собрание · Покупки · 2 шт"),
        "shopping row should still include quantity for contrast: {all_labels:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_filters_list_kind_unassigned_multi_priorities_and_multi_tags_and() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner = household.owner();
    let now = Utc.with_ymd_and_hms(2026, 11, 2, 10, 0, 0).unwrap();

    let mut urgent_both = support::new_item(household.tasks_list_id, "Срочная с двумя тегами");
    urgent_both.priority = ItemPriority::Urgent;
    urgent_both.tags = vec!["Дом".into(), "Срочно".into()];
    let urgent_both = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        urgent_both,
    )
    .await;

    let mut high_both_assigned =
        support::new_item(household.tasks_list_id, "Важная назначенная с двумя тегами");
    high_both_assigned.priority = ItemPriority::High;
    high_both_assigned.assignee_user_id = Some(household.member_id);
    high_both_assigned.tags = vec!["дом".into(), "срочно".into(), "лишний".into()];
    let high_both_assigned = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        high_both_assigned,
    )
    .await;

    let mut high_one_tag = support::new_item(household.tasks_list_id, "Важная с одним тегом");
    high_one_tag.priority = ItemPriority::High;
    high_one_tag.tags = vec!["дом".into()];
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        high_one_tag,
    )
    .await;

    let mut normal_both = support::new_item(household.tasks_list_id, "Обычная с двумя тегами");
    normal_both.priority = ItemPriority::Normal;
    normal_both.tags = vec!["дом".into(), "срочно".into()];
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        normal_both,
    )
    .await;

    let mut shopping_urgent =
        support::new_item(household.shopping_list_id, "Срочная покупка с двумя тегами");
    shopping_urgent.priority = ItemPriority::Urgent;
    shopping_urgent.tags = vec!["дом".into(), "срочно".into()];
    let shopping_urgent = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &owner,
        shopping_urgent,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");

    // list_kind + multi-priorities + multi-tags (AND)
    let filters = SearchFilters {
        spec: FilterSpec {
            list_kind: Some(ListKind::Tasks),
            priorities: vec![ItemPriority::Urgent, ItemPriority::High],
            tags: vec!["ДОМ".into(), "срочно".into()],
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &filters,
    )
    .await
    .expect("multi filter search");
    let ids: HashSet<Uuid> = hits.iter().map(|hit| hit.item.id).collect();
    assert_eq!(ids, HashSet::from([urgent_both.id, high_both_assigned.id]));

    // Добавляем unassigned — остаётся только urgent_both.
    let unassigned_filters = SearchFilters {
        spec: FilterSpec {
            assignee: AssigneeFilter::Unassigned,
            ..filters.spec.clone()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &unassigned_filters,
    )
    .await
    .expect("unassigned search");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![urgent_both.id]
    );

    // Фильтр только по list_kind = Shopping.
    let shopping_filters = SearchFilters {
        spec: FilterSpec {
            list_kind: Some(ListKind::Shopping),
            ..FilterSpec::default()
        },
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &shopping_filters,
    )
    .await
    .expect("shopping list_kind");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![shopping_urgent.id]
    );

    // AssigneeFilter::Mine без viewer_user_id -> Validation.
    let mine_no_viewer = SearchFilters {
        spec: FilterSpec {
            assignee: AssigneeFilter::Mine,
            ..FilterSpec::default()
        },
        viewer_user_id: None,
        ..SearchFilters::default()
    };
    assert!(matches!(
        items::search(
            &mut conn,
            household.household_id,
            "Europe/Moscow",
            "Europe/Moscow",
            now,
            &mine_no_viewer,
        )
        .await,
        Err(DomainError::Validation(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_due_presets_handle_tasks_events_and_viewer_vs_household_timezones() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner = household.owner();

    // 2026-11-02 10:00 MSK = 2026-11-02 07:00 UTC.
    let now = Utc.with_ymd_and_hms(2026, 11, 2, 7, 0, 0).unwrap();

    let mut yesterday_all_day = support::new_item(household.tasks_list_id, "Вчерашняя вседневная");
    yesterday_all_day.due_date = NaiveDate::from_ymd_opt(2026, 11, 1);
    let yesterday_all_day = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        yesterday_all_day,
    )
    .await;

    let mut today_all_day = support::new_item(household.tasks_list_id, "Сегодняшняя вседневная");
    today_all_day.due_date = NaiveDate::from_ymd_opt(2026, 11, 2);
    let today_all_day = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        today_all_day,
    )
    .await;

    // 09:00 MSK = 06:00 UTC (просрочена в 10:00, но всё ещё «на сегодня»).
    let mut today_morning = support::new_item(household.tasks_list_id, "Сегодня 09:00");
    today_morning.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 2, 6, 0, 0).unwrap());
    let today_morning = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        today_morning,
    )
    .await;

    // 18:00 MSK = 15:00 UTC.
    let mut today_evening = support::new_item(household.tasks_list_id, "Сегодня 18:00");
    today_evening.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 2, 15, 0, 0).unwrap());
    let today_evening = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        today_evening,
    )
    .await;

    let mut tomorrow_all_day = support::new_item(household.tasks_list_id, "Завтрашняя");
    tomorrow_all_day.due_date = NaiveDate::from_ymd_opt(2026, 11, 3);
    let tomorrow_all_day = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        tomorrow_all_day,
    )
    .await;

    // +6 дней (2026-11-08) — входит в next_7_days.
    let mut day6 = support::new_item(household.tasks_list_id, "Через 6 дней");
    day6.due_date = NaiveDate::from_ymd_opt(2026, 11, 8);
    let day6 =
        support::create_item(&db.pool, &household, household.tasks_list_id, &owner, day6).await;

    // +7 дней (2026-11-09) — не входит в next_7_days.
    let mut day7 = support::new_item(household.tasks_list_id, "Через 7 дней");
    day7.due_date = NaiveDate::from_ymd_opt(2026, 11, 9);
    let day7 =
        support::create_item(&db.pool, &household, household.tasks_list_id, &owner, day7).await;

    let no_due = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        support::new_item(household.tasks_list_id, "Без срока"),
    )
    .await;

    // События:
    let mut yesterday_event = support::new_item(household.events_list_id, "Вчерашнее событие");
    yesterday_event.due_date = NaiveDate::from_ymd_opt(2026, 11, 1);
    let yesterday_event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        yesterday_event,
    )
    .await;

    // Завершившееся утром событие (08:00–09:00 MSK = 05:00–06:00 UTC).
    let mut past_morning_event =
        support::new_item(household.events_list_id, "Завершившееся утром событие");
    past_morning_event.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 2, 5, 0, 0).unwrap());
    past_morning_event.end_at = Some(Utc.with_ymd_and_hms(2026, 11, 2, 6, 0, 0).unwrap());
    let past_morning_event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        past_morning_event,
    )
    .await;

    // Многодневное событие со вчера по завтра.
    let mut multiday_event = support::new_item(household.events_list_id, "Многодневное событие");
    multiday_event.due_date = NaiveDate::from_ymd_opt(2026, 11, 1);
    multiday_event.end_date = NaiveDate::from_ymd_opt(2026, 11, 3);
    let multiday_event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        multiday_event,
    )
    .await;

    // Завтрашнее событие со временем (12:00 MSK = 09:00 UTC).
    let mut tomorrow_event = support::new_item(household.events_list_id, "Завтрашнее событие");
    tomorrow_event.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 3, 9, 0, 0).unwrap());
    let tomorrow_event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        tomorrow_event,
    )
    .await;

    // F1: вседневное событие на 2026-11-02 (без end_date) — различает bounds.household_today и bounds.today.
    let mut today_all_day_event =
        support::new_item(household.events_list_id, "Вседневное событие сегодня");
    today_all_day_event.due_date = NaiveDate::from_ymd_opt(2026, 11, 2);
    let today_all_day_event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        today_all_day_event,
    )
    .await;

    // F1: timed-событие через полночь (2026-11-02 23:30 MSK = 20:30 UTC, без end_at -> +1ч до 00:30 MSK 3 ноя).
    let mut midnight_event =
        support::new_item(household.events_list_id, "Позднее событие через полночь");
    midnight_event.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 2, 20, 30, 0).unwrap());
    let midnight_event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        midnight_event,
    )
    .await;

    // F1: событие на 2026-11-09 — за границей next_7_days для 2026-11-02.
    let mut day7_event = support::new_item(household.events_list_id, "Событие через 7 дней");
    day7_event.due_date = NaiveDate::from_ymd_opt(2026, 11, 9);
    let day7_event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        day7_event,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let run_preset = |preset: DuePreset| SearchFilters {
        spec: FilterSpec {
            due: Some(preset),
            ..FilterSpec::default()
        },
        limit: 50,
        ..SearchFilters::default()
    };

    // Overdue: вчерашняя вседневная и сегодняшняя на 09:00; без сегодняшней вседневной и без событий.
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &run_preset(DuePreset::Overdue),
    )
    .await
    .expect("overdue");
    let ids: HashSet<Uuid> = hits.iter().map(|h| h.item.id).collect();
    assert_eq!(ids, HashSet::from([yesterday_all_day.id, today_morning.id]));

    // Today: все сегодняшние задачи (09:00, 18:00, вседневная) + сегодняшние/продолжающиеся события; без завершившегося утром.
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &run_preset(DuePreset::Today),
    )
    .await
    .expect("today");
    let ids: HashSet<Uuid> = hits.iter().map(|h| h.item.id).collect();
    assert_eq!(
        ids,
        HashSet::from([
            today_all_day.id,
            today_morning.id,
            today_evening.id,
            multiday_event.id,
            today_all_day_event.id,
            midnight_event.id,
        ])
    );

    // Tomorrow: завтрашняя задача + многодневное событие + завтрашнее событие + событие через полночь (COALESCE(end_at, due_at + 1h) > tomorrow_start).
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &run_preset(DuePreset::Tomorrow),
    )
    .await
    .expect("tomorrow");
    let ids: HashSet<Uuid> = hits.iter().map(|h| h.item.id).collect();
    assert_eq!(
        ids,
        HashSet::from([
            tomorrow_all_day.id,
            multiday_event.id,
            tomorrow_event.id,
            midnight_event.id,
        ])
    );

    // Next7Days: [2026-11-02..2026-11-09) + непрошедшие события до 2026-11-09; без yesterday_all_day, day7, day7_event, past_morning_event, yesterday_event.
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &run_preset(DuePreset::Next7Days),
    )
    .await
    .expect("next_7_days");
    let ids: HashSet<Uuid> = hits.iter().map(|h| h.item.id).collect();
    assert_eq!(
        ids,
        HashSet::from([
            today_all_day.id,
            today_morning.id,
            today_evening.id,
            tomorrow_all_day.id,
            day6.id,
            multiday_event.id,
            tomorrow_event.id,
            today_all_day_event.id,
            midnight_event.id,
        ])
    );

    // NoDue: только no_due.
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &run_preset(DuePreset::NoDue),
    )
    .await
    .expect("no_due");
    assert_eq!(
        hits.iter().map(|h| h.item.id).collect::<Vec<_>>(),
        vec![no_due.id]
    );

    // HasDue: все элементы со сроком, кроме no_due.
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &run_preset(DuePreset::HasDue),
    )
    .await
    .expect("has_due");
    let ids: HashSet<Uuid> = hits.iter().map(|h| h.item.id).collect();
    assert_eq!(
        ids,
        HashSet::from([
            yesterday_all_day.id,
            today_all_day.id,
            today_morning.id,
            today_evening.id,
            tomorrow_all_day.id,
            day6.id,
            day7.id,
            yesterday_event.id,
            past_morning_event.id,
            multiday_event.id,
            tomorrow_event.id,
            today_all_day_event.id,
            midnight_event.id,
            day7_event.id,
        ])
    );

    // Разные пояса: 2026-11-02 18:00 UTC = 21:00 MSK (2 ноя) и 04:00 VLAT (3 ноя).
    let tz_now = Utc.with_ymd_and_hms(2026, 11, 2, 18, 0, 0).unwrap();
    let (vlat_today, _) = items::search(
        &mut conn,
        household.household_id,
        "Asia/Vladivostok",
        "Europe/Moscow",
        tz_now,
        &run_preset(DuePreset::Today),
    )
    .await
    .expect("today in Vladivostok");
    let vlat_today_ids: HashSet<Uuid> = vlat_today.iter().map(|h| h.item.id).collect();
    assert!(
        vlat_today_ids.contains(&tomorrow_all_day.id),
        "2026-11-03 task must be today in Asia/Vladivostok"
    );
    assert!(
        !vlat_today_ids.contains(&today_all_day.id),
        "2026-11-02 task is already yesterday in Asia/Vladivostok"
    );
    assert!(
        vlat_today_ids.contains(&multiday_event.id),
        "multiday event ending 2026-11-03 is still active"
    );
    assert!(
        vlat_today_ids.contains(&today_all_day_event.id),
        "all-day event on 2026-11-02 is still not past in household tz (Europe/Moscow = 2026-11-02)"
    );

    let (vlat_overdue, _) = items::search(
        &mut conn,
        household.household_id,
        "Asia/Vladivostok",
        "Europe/Moscow",
        tz_now,
        &run_preset(DuePreset::Overdue),
    )
    .await
    .expect("overdue in Vladivostok");
    let vlat_overdue_ids: HashSet<Uuid> = vlat_overdue.iter().map(|h| h.item.id).collect();
    assert!(vlat_overdue_ids.contains(&today_all_day.id));
    assert!(!vlat_overdue_ids.contains(&tomorrow_all_day.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_all_five_sorts_cursor_pagination_and_rank_preservation() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner = household.owner();
    let now = Utc.with_ymd_and_hms(2026, 11, 2, 10, 0, 0).unwrap();

    let mut a = support::new_item(household.tasks_list_id, "Купить молоко");
    a.priority = ItemPriority::Low;
    a.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 5, 10, 0, 0).unwrap());
    let a = support::create_item(&db.pool, &household, household.tasks_list_id, &owner, a).await;

    let mut b = support::new_item(household.tasks_list_id, "Молоко и хлеб");
    b.priority = ItemPriority::Urgent;
    b.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 3, 10, 0, 0).unwrap());
    let b = support::create_item(&db.pool, &household, household.tasks_list_id, &owner, b).await;

    let mut c = support::new_item(household.tasks_list_id, "Проверить холодильник");
    c.notes = Some("Есть ли молоко".into());
    c.priority = ItemPriority::High;
    c.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 3, 10, 0, 0).unwrap());
    let c = support::create_item(&db.pool, &household, household.tasks_list_id, &owner, c).await;

    let mut d = support::new_item(household.tasks_list_id, "Заказ продуктов");
    d.notes = Some("молоко 2 литра".into());
    d.priority = ItemPriority::Urgent;
    // Без срока -> sort_due = 9999-12-31.
    let d = support::create_item(&db.pool, &household, household.tasks_list_id, &owner, d).await;

    // F2: дополнительный элемент с равными created_at (с c), updated_at (с b),
    // а также due_at/priority (с c), чтобы все tie-breaker ветки пересекали границу страниц.
    let mut e = support::new_item(household.tasks_list_id, "Убрать на кухне");
    e.notes = Some("свежее молоко".into());
    e.priority = ItemPriority::High;
    e.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 3, 10, 0, 0).unwrap());
    let e = support::create_item(&db.pool, &household, household.tasks_list_id, &owner, e).await;

    // Задаём детерминированные created_at / updated_at (c и e имеют равный created_at, b и e — равный updated_at).
    let mut conn = db.pool.acquire().await.expect("connection");
    let timestamps = [
        (a.id, 1_i64, 4_i64),
        (b.id, 2_i64, 2_i64),
        (c.id, 3_i64, 1_i64),
        (d.id, 4_i64, 3_i64),
        (e.id, 3_i64, 2_i64),
    ];
    for (id, created_min, updated_min) in timestamps {
        sqlx::query("UPDATE items SET created_at = $2, updated_at = $3 WHERE id = $1")
            .bind(id)
            .bind(now + Duration::minutes(created_min))
            .bind(now + Duration::minutes(updated_min))
            .execute(&mut *conn)
            .await
            .expect("update timestamps");
    }

    // Хелпер: собрать все страницы с limit = 1 (F2: каждый переход пересекает границу страниц).
    async fn collect_all(
        conn: &mut sqlx::PgConnection,
        household_id: Uuid,
        now: chrono::DateTime<Utc>,
        spec: FilterSpec,
    ) -> (Vec<items::SearchHit>, Option<String>) {
        let mut filters = SearchFilters {
            spec,
            viewer_user_id: None,
            limit: 1,
            cursor: None,
        };
        let mut all = Vec::new();
        let mut first_cursor = None;
        for _ in 0..20 {
            let (hits, next) = items::search(
                conn,
                household_id,
                "Europe/Moscow",
                "Europe/Moscow",
                now,
                &filters,
            )
            .await
            .expect("search page");
            if first_cursor.is_none() {
                first_cursor = next.clone();
            }
            all.extend(hits);
            match next {
                Some(token) => {
                    filters.cursor = Some(decode_cursor(&token).expect("decode cursor"));
                }
                None => break,
            }
        }
        (all, first_cursor)
    }

    // 1. Default без q: sort_due ASC, id ASC -> b/c/e (Nov 3, id ASC), a (Nov 5), d (no due).
    let (hits, default_no_q_cursor) = collect_all(
        &mut conn,
        household.household_id,
        now,
        FilterSpec {
            sort: SearchSort::Default,
            ..FilterSpec::default()
        },
    )
    .await;
    let mut nov3 = [b.id, c.id, e.id];
    nov3.sort();
    assert_eq!(
        hits.iter().map(|h| h.item.id).collect::<Vec<_>>(),
        vec![nov3[0], nov3[1], nov3[2], a.id, d.id]
    );
    assert!(hits.iter().all(|h| h.rank == 0.0));

    // 2. Default с q: title matches (b, a) раньше notes-only (c, d, e).
    let (hits, default_with_q_cursor) = collect_all(
        &mut conn,
        household.household_id,
        now,
        FilterSpec {
            q: Some("молоко".into()),
            sort: SearchSort::Default,
            ..FilterSpec::default()
        },
    )
    .await;
    assert_eq!(hits.len(), 5);
    assert!(hits[0].rank > hits[2].rank);
    let top2: HashSet<Uuid> = hits[..2].iter().map(|h| h.item.id).collect();
    assert_eq!(top2, HashSet::from([a.id, b.id]));
    let all_ids: HashSet<Uuid> = hits.iter().map(|h| h.item.id).collect();
    assert_eq!(all_ids, HashSet::from([a.id, b.id, c.id, d.id, e.id]));

    // 3. DueAsc: sort_due ASC, priority DESC, id ASC -> b (Nov 3, Urgent), c/e (Nov 3, High, id ASC), a (Nov 5, Low), d (no due, Urgent).
    let (hits, due_asc_cursor) = collect_all(
        &mut conn,
        household.household_id,
        now,
        FilterSpec {
            q: Some("молоко".into()),
            sort: SearchSort::DueAsc,
            ..FilterSpec::default()
        },
    )
    .await;
    let mut ce_asc = [c.id, e.id];
    ce_asc.sort();
    assert_eq!(
        hits.iter().map(|h| h.item.id).collect::<Vec<_>>(),
        vec![b.id, ce_asc[0], ce_asc[1], a.id, d.id]
    );
    // rank сохраняется даже при не-Default сортировке.
    assert!(hits.iter().all(|h| h.rank > 0.0));

    // 4. PriorityDesc: priority DESC, sort_due ASC, id ASC -> b (Urgent, Nov 3), d (Urgent, no due), c/e (High, Nov 3, id ASC), a (Low, Nov 5).
    let (hits, _) = collect_all(
        &mut conn,
        household.household_id,
        now,
        FilterSpec {
            sort: SearchSort::PriorityDesc,
            ..FilterSpec::default()
        },
    )
    .await;
    assert_eq!(
        hits.iter().map(|h| h.item.id).collect::<Vec<_>>(),
        vec![b.id, d.id, ce_asc[0], ce_asc[1], a.id]
    );

    // 5. CreatedDesc: d (4), c/e (3, id DESC), b (2), a (1).
    let (hits, _) = collect_all(
        &mut conn,
        household.household_id,
        now,
        FilterSpec {
            sort: SearchSort::CreatedDesc,
            ..FilterSpec::default()
        },
    )
    .await;
    let mut ce_desc = [c.id, e.id];
    ce_desc.sort();
    ce_desc.reverse();
    assert_eq!(
        hits.iter().map(|h| h.item.id).collect::<Vec<_>>(),
        vec![d.id, ce_desc[0], ce_desc[1], b.id, a.id]
    );

    // 6. UpdatedDesc: a (4), d (3), b/e (2, id DESC), c (1).
    let (hits, _) = collect_all(
        &mut conn,
        household.household_id,
        now,
        FilterSpec {
            sort: SearchSort::UpdatedDesc,
            ..FilterSpec::default()
        },
    )
    .await;
    let mut be_desc = [b.id, e.id];
    be_desc.sort();
    be_desc.reverse();
    assert_eq!(
        hits.iter().map(|h| h.item.id).collect::<Vec<_>>(),
        vec![a.id, d.id, be_desc[0], be_desc[1], c.id]
    );

    // Несовместимый курсор: другой sort и другой has_query -> Validation.
    let bad_sort = SearchFilters {
        spec: FilterSpec {
            sort: SearchSort::CreatedDesc,
            ..FilterSpec::default()
        },
        cursor: Some(decode_cursor(&due_asc_cursor.expect("cursor")).expect("decode")),
        ..SearchFilters::default()
    };
    assert!(matches!(
        items::search(
            &mut conn,
            household.household_id,
            "Europe/Moscow",
            "Europe/Moscow",
            now,
            &bad_sort,
        )
        .await,
        Err(DomainError::Validation(_))
    ));

    let bad_has_query = SearchFilters {
        spec: FilterSpec {
            sort: SearchSort::Default,
            ..FilterSpec::default()
        },
        cursor: Some(decode_cursor(&default_with_q_cursor.expect("cursor")).expect("decode")),
        ..SearchFilters::default()
    };
    assert!(matches!(
        items::search(
            &mut conn,
            household.household_id,
            "Europe/Moscow",
            "Europe/Moscow",
            now,
            &bad_has_query,
        )
        .await,
        Err(DomainError::Validation(_))
    ));

    let bad_has_query_reverse = SearchFilters {
        spec: FilterSpec {
            q: Some("молоко".into()),
            sort: SearchSort::Default,
            ..FilterSpec::default()
        },
        cursor: Some(decode_cursor(&default_no_q_cursor.expect("cursor")).expect("decode")),
        ..SearchFilters::default()
    };
    assert!(matches!(
        items::search(
            &mut conn,
            household.household_id,
            "Europe/Moscow",
            "Europe/Moscow",
            now,
            &bad_has_query_reverse,
        )
        .await,
        Err(DomainError::Validation(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_filtered_page_handles_over_50_items_and_clamps_page() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner = household.owner();
    let now = Utc.with_ymd_and_hms(2026, 11, 2, 10, 0, 0).unwrap();

    let mut conn = db.pool.acquire().await.expect("connection");
    let mut created_ids = Vec::with_capacity(55);
    for idx in 0..55_u32 {
        let item = support::create_item(
            &db.pool,
            &household,
            household.tasks_list_id,
            &owner,
            support::new_item(household.tasks_list_id, &format!("Пункт списка {idx:02}")),
        )
        .await;
        sqlx::query("UPDATE items SET created_at = $2 WHERE id = $1")
            .bind(item.id)
            .bind(now + Duration::seconds(i64::from(idx)))
            .execute(&mut *conn)
            .await
            .expect("deterministic created_at");
        created_ids.push(item.id);
    }
    // Ожидаемый порядок CreatedDesc: от idx=54 к idx=0.
    let expected_desc: Vec<Uuid> = created_ids.into_iter().rev().collect();

    // F3: проверяем и с q (CTE candidates), и с q: None (без CTE candidates).
    for q in [Some("Пункт списка".to_owned()), None] {
        let spec = FilterSpec {
            q,
            sort: SearchSort::CreatedDesc,
            ..FilterSpec::default()
        };

        // Первая страница.
        let first = items::list_filtered_page(
            &mut conn,
            household.household_id,
            "Europe/Moscow",
            "Europe/Moscow",
            now,
            &spec,
            None,
            0,
            8,
        )
        .await
        .expect("first page");
        assert_eq!(first.total, 55);
        assert_eq!(first.page, 0);
        let first_ids: Vec<Uuid> = first.hits.iter().map(|h| h.item.id).collect();
        assert_eq!(first_ids, expected_desc[0..8]);

        // Последняя страница (7-я, индекс 6): 55 - 48 = 7 элементов (без потолка 50).
        let last = items::list_filtered_page(
            &mut conn,
            household.household_id,
            "Europe/Moscow",
            "Europe/Moscow",
            now,
            &spec,
            None,
            6,
            8,
        )
        .await
        .expect("last page");
        assert_eq!(last.total, 55);
        assert_eq!(last.page, 6);
        let last_ids: Vec<Uuid> = last.hits.iter().map(|h| h.item.id).collect();
        assert_eq!(last_ids, expected_desc[48..55]);
        assert!(
            first_ids.iter().all(|id| !last_ids.contains(id)),
            "first and last pages must be disjoint"
        );

        // Запрос за пределами числа страниц clamp-ится к последней странице.
        let clamped = items::list_filtered_page(
            &mut conn,
            household.household_id,
            "Europe/Moscow",
            "Europe/Moscow",
            now,
            &spec,
            None,
            99,
            8,
        )
        .await
        .expect("clamped page");
        assert_eq!(clamped.total, 55);
        assert_eq!(clamped.page, 6);
        let clamped_ids: Vec<Uuid> = clamped.hits.iter().map(|h| h.item.id).collect();
        assert_eq!(clamped_ids, last_ids);
    }

    // Пустая выборка -> total = 0, page = 0.
    let empty_spec = FilterSpec {
        q: Some("несуществующий-текст-xyz".into()),
        ..FilterSpec::default()
    };
    let empty = items::list_filtered_page(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &empty_spec,
        None,
        5,
        8,
    )
    .await
    .expect("empty page");
    assert_eq!(empty.total, 0);
    assert_eq!(empty.page, 0);
    assert!(empty.hits.is_empty());

    // page_size == 0 -> Validation.
    let invalid_spec = FilterSpec {
        q: Some("Пункт списка".into()),
        sort: SearchSort::CreatedDesc,
        ..FilterSpec::default()
    };
    assert!(matches!(
        items::list_filtered_page(
            &mut conn,
            household.household_id,
            "Europe/Moscow",
            "Europe/Moscow",
            now,
            &invalid_spec,
            None,
            0,
            0,
        )
        .await,
        Err(DomainError::Validation(_))
    ));
}

async fn telegram_household(pool: &sqlx::PgPool, telegram_id: i64) -> TestHousehold {
    let (household_id, owner_id): (Uuid, Uuid) = sqlx::query_as(
        "SELECT household_id, id FROM users WHERE telegram_user_id = $1 AND deleted_at IS NULL",
    )
    .bind(telegram_id)
    .fetch_one(pool)
    .await
    .expect("user");
    let list = |kind: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM lists WHERE household_id = $1 AND kind = $2::list_kind AND is_default",
            )
            .bind(household_id)
            .bind(kind)
            .fetch_one(&pool)
            .await
            .expect("list")
        }
    };
    TestHousehold {
        household_id,
        owner_id,
        member_id: owner_id,
        tasks_list_id: list("tasks").await,
        shopping_list_id: list("shopping").await,
        events_list_id: list("events").await,
    }
}

fn app_with_clock(pool: &sqlx::PgPool, now: chrono::DateTime<Utc>) -> Router {
    build_router(
        AppState::new(pool.clone(), Audit::new(pool.clone())).with_clock(Arc::new(move || now)),
    )
}

fn response_ids(body: &Value) -> Vec<Uuid> {
    body["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|entry| {
            Uuid::parse_str(entry["id"].as_str().expect("id string")).expect("valid item uuid")
        })
        .collect()
}

fn assert_validation_error(status: StatusCode, body: &Value, context: &str) {
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "expected 422 for {context}, got {status} with body {body}"
    );
    assert_eq!(
        body["error"]["code"], "validation_error",
        "expected validation_error envelope for {context}, got {body}"
    );
    assert!(
        body["error"]["message"].is_string(),
        "expected string error.message for {context}, got {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_search_due_presets_with_fixed_clock() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner = household.owner();
    let token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;

    // 2026-11-02 10:00 MSK = 2026-11-02 07:00 UTC.
    let now = Utc.with_ymd_and_hms(2026, 11, 2, 7, 0, 0).unwrap();
    let app = app_with_clock(&db.pool, now);

    let mut yesterday_all_day = support::new_item(household.tasks_list_id, "Вчерашняя вседневная");
    yesterday_all_day.due_date = NaiveDate::from_ymd_opt(2026, 11, 1);
    let yesterday_all_day = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        yesterday_all_day,
    )
    .await;

    let mut today_all_day = support::new_item(household.tasks_list_id, "Сегодняшняя вседневная");
    today_all_day.due_date = NaiveDate::from_ymd_opt(2026, 11, 2);
    let today_all_day = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        today_all_day,
    )
    .await;

    // 09:00 MSK = 06:00 UTC (до now).
    let mut today_morning = support::new_item(household.tasks_list_id, "Сегодня 09:00");
    today_morning.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 2, 6, 0, 0).unwrap());
    let today_morning = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        today_morning,
    )
    .await;

    // 18:00 MSK = 15:00 UTC (после now).
    let mut today_evening = support::new_item(household.tasks_list_id, "Сегодня 18:00");
    today_evening.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 2, 15, 0, 0).unwrap());
    let today_evening = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        today_evening,
    )
    .await;

    let mut tomorrow_all_day = support::new_item(household.tasks_list_id, "Завтрашняя");
    tomorrow_all_day.due_date = NaiveDate::from_ymd_opt(2026, 11, 3);
    let tomorrow_all_day = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        tomorrow_all_day,
    )
    .await;

    let mut day6 = support::new_item(household.tasks_list_id, "Через 6 дней");
    day6.due_date = NaiveDate::from_ymd_opt(2026, 11, 8);
    let day6 =
        support::create_item(&db.pool, &household, household.tasks_list_id, &owner, day6).await;

    let mut day7 = support::new_item(household.tasks_list_id, "Через 7 дней");
    day7.due_date = NaiveDate::from_ymd_opt(2026, 11, 9);
    let day7 =
        support::create_item(&db.pool, &household, household.tasks_list_id, &owner, day7).await;

    let no_due = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        support::new_item(household.tasks_list_id, "Без срока"),
    )
    .await;

    let mut yesterday_event = support::new_item(household.events_list_id, "Вчерашнее событие");
    yesterday_event.due_date = NaiveDate::from_ymd_opt(2026, 11, 1);
    let yesterday_event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        yesterday_event,
    )
    .await;

    // 08:00–09:00 MSK = 05:00–06:00 UTC (уже завершилось к 10:00 MSK).
    let mut past_morning_event =
        support::new_item(household.events_list_id, "Завершившееся утром событие");
    past_morning_event.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 2, 5, 0, 0).unwrap());
    past_morning_event.end_at = Some(Utc.with_ymd_and_hms(2026, 11, 2, 6, 0, 0).unwrap());
    let past_morning_event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        past_morning_event,
    )
    .await;

    let mut multiday_event = support::new_item(household.events_list_id, "Многодневное событие");
    multiday_event.due_date = NaiveDate::from_ymd_opt(2026, 11, 1);
    multiday_event.end_date = NaiveDate::from_ymd_opt(2026, 11, 3);
    let multiday_event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        multiday_event,
    )
    .await;

    let mut tomorrow_event = support::new_item(household.events_list_id, "Завтрашнее событие");
    tomorrow_event.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 3, 9, 0, 0).unwrap());
    let tomorrow_event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        tomorrow_event,
    )
    .await;

    let get_ids = |preset: &'static str| {
        let app = app.clone();
        let token = token.clone();
        async move {
            let (status, body) = support::request(
                &app,
                Method::GET,
                &format!("/api/v1/search?due={preset}&limit=50"),
                Some(&token),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "due={preset} failed: {body}");
            response_ids(&body).into_iter().collect::<HashSet<_>>()
        }
    };

    assert_eq!(
        get_ids("overdue").await,
        HashSet::from([yesterday_all_day.id, today_morning.id])
    );
    assert_eq!(
        get_ids("today").await,
        HashSet::from([
            today_all_day.id,
            today_morning.id,
            today_evening.id,
            multiday_event.id,
        ])
    );
    assert_eq!(
        get_ids("tomorrow").await,
        HashSet::from([tomorrow_all_day.id, multiday_event.id, tomorrow_event.id])
    );
    assert_eq!(
        get_ids("next_7_days").await,
        HashSet::from([
            today_all_day.id,
            today_morning.id,
            today_evening.id,
            tomorrow_all_day.id,
            day6.id,
            multiday_event.id,
            tomorrow_event.id,
        ])
    );
    assert_eq!(get_ids("no_due").await, HashSet::from([no_due.id]));
    assert_eq!(
        get_ids("has_due").await,
        HashSet::from([
            yesterday_all_day.id,
            today_all_day.id,
            today_morning.id,
            today_evening.id,
            tomorrow_all_day.id,
            day6.id,
            day7.id,
            yesterday_event.id,
            past_morning_event.id,
            multiday_event.id,
            tomorrow_event.id,
        ])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_search_multi_filters_unassigned_list_kind_and_compat() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner = household.owner();
    let token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let now = Utc.with_ymd_and_hms(2026, 11, 2, 7, 0, 0).unwrap();
    let app = app_with_clock(&db.pool, now);

    let mut conn = db.pool.acquire().await.expect("connection");
    let checklist_list = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Checklist,
        "Сборы",
        now,
    )
    .await
    .expect("checklist list");

    let mut task_urgent_unassigned =
        support::new_item(household.tasks_list_id, "Срочная общая задача");
    task_urgent_unassigned.priority = ItemPriority::Urgent;
    task_urgent_unassigned.tags = vec!["Дом".into(), "Срочно".into()];
    let task_urgent_unassigned = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        task_urgent_unassigned,
    )
    .await;

    let mut task_high_assigned =
        support::new_item(household.tasks_list_id, "Важная назначенная задача");
    task_high_assigned.priority = ItemPriority::High;
    task_high_assigned.assignee_user_id = Some(household.member_id);
    task_high_assigned.tags = vec!["дом".into(), "срочно".into()];
    let task_high_assigned = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        task_high_assigned,
    )
    .await;

    let mut task_one_tag = support::new_item(household.tasks_list_id, "Задача с одним тегом");
    task_one_tag.priority = ItemPriority::Urgent;
    task_one_tag.tags = vec!["дом".into()];
    let task_one_tag = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        task_one_tag,
    )
    .await;

    let mut shopping_item = support::new_item(household.shopping_list_id, "Молоко");
    shopping_item.priority = ItemPriority::Urgent;
    shopping_item.tags = vec!["дом".into(), "срочно".into()];
    let shopping_item = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &owner,
        shopping_item,
    )
    .await;

    let checklist_item = support::create_item(
        &db.pool,
        &household,
        checklist_list.id,
        &owner,
        support::new_item(checklist_list.id, "Взять паспорт"),
    )
    .await;

    let mut event_item = support::new_item(household.events_list_id, "Встреча");
    event_item.due_at = Some(now + Duration::hours(3));
    let event_item = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &owner,
        event_item,
    )
    .await;

    // Мульти-tag (AND), мульти-priority, list_kind=tasks.
    let (status, body) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?list_kind=tasks&priority=urgent&priority=high&tag=%D0%B4%D0%BE%D0%BC&tag=%D1%81%D1%80%D0%BE%D1%87%D0%BD%D0%BE",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        response_ids(&body).into_iter().collect::<HashSet<_>>(),
        HashSet::from([task_urgent_unassigned.id, task_high_assigned.id])
    );

    // Пустой ?tag=, unassigned=false (no-op) и неизвестные query-ключи -> 200.
    let (status, body) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?tag=&tag=%20%20&unassigned=false&unknown=1&extra=foo&limit=50",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        response_ids(&body).into_iter().collect::<HashSet<_>>(),
        HashSet::from([
            task_urgent_unassigned.id,
            task_high_assigned.id,
            task_one_tag.id,
            shopping_item.id,
            checklist_item.id,
            event_item.id,
        ])
    );

    // unassigned=true -> только элементы без исполнителя.
    let (status, body) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?list_kind=tasks&unassigned=true",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        response_ids(&body).into_iter().collect::<HashSet<_>>(),
        HashSet::from([task_urgent_unassigned.id, task_one_tag.id])
    );

    // Все 4 значения list_kind: tasks, shopping, checklist, events.
    for (kind, expected) in [
        (
            "tasks",
            HashSet::from([
                task_urgent_unassigned.id,
                task_high_assigned.id,
                task_one_tag.id,
            ]),
        ),
        ("shopping", HashSet::from([shopping_item.id])),
        ("checklist", HashSet::from([checklist_item.id])),
        ("events", HashSet::from([event_item.id])),
    ] {
        let (status, body) = support::request(
            &app,
            Method::GET,
            &format!("/api/v1/search?list_kind={kind}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "list_kind={kind}: {body}");
        assert_eq!(
            response_ids(&body).into_iter().collect::<HashSet<_>>(),
            expected,
            "list_kind={kind}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_search_sorts_rank_legacy_cursor_and_cursor_validation() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner = household.owner();
    let token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let now = Utc.with_ymd_and_hms(2026, 11, 2, 10, 0, 0).unwrap();
    let app = app_with_clock(&db.pool, now);

    let mut a = support::new_item(household.tasks_list_id, "Купить молоко");
    a.priority = ItemPriority::Low;
    a.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 5, 10, 0, 0).unwrap());
    let a = support::create_item(&db.pool, &household, household.tasks_list_id, &owner, a).await;

    let mut b = support::new_item(household.tasks_list_id, "Молоко и хлеб");
    b.priority = ItemPriority::Urgent;
    b.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 3, 10, 0, 0).unwrap());
    let b = support::create_item(&db.pool, &household, household.tasks_list_id, &owner, b).await;

    let mut c = support::new_item(household.tasks_list_id, "Проверить холодильник");
    c.notes = Some("Есть ли молоко".into());
    c.priority = ItemPriority::High;
    c.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 3, 10, 0, 0).unwrap());
    let c = support::create_item(&db.pool, &household, household.tasks_list_id, &owner, c).await;

    let mut d = support::new_item(household.tasks_list_id, "Заказ продуктов");
    d.notes = Some("молоко 2 литра".into());
    d.priority = ItemPriority::Urgent;
    let d = support::create_item(&db.pool, &household, household.tasks_list_id, &owner, d).await;

    let mut conn = db.pool.acquire().await.expect("connection");
    for (id, created_min, updated_min) in [
        (a.id, 1_i64, 4_i64),
        (b.id, 2_i64, 2_i64),
        (c.id, 3_i64, 1_i64),
        (d.id, 4_i64, 3_i64),
    ] {
        sqlx::query("UPDATE items SET created_at = $2, updated_at = $3 WHERE id = $1")
            .bind(id)
            .bind(now + Duration::minutes(created_min))
            .bind(now + Duration::minutes(updated_min))
            .execute(&mut *conn)
            .await
            .expect("update timestamps");
    }

    let q_milk = "%D0%BC%D0%BE%D0%BB%D0%BE%D0%BA%D0%BE";

    // 1. default без q: sort_due ASC, id ASC; rank == 0.0.
    let (status, body) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?sort=default",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut nov3 = [b.id, c.id];
    nov3.sort();
    assert_eq!(response_ids(&body), vec![nov3[0], nov3[1], a.id, d.id]);
    assert!(
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["rank"].as_f64() == Some(0.0))
    );

    // 2. default с q: title-совпадения (a, b) выше notes-only (c, d); rank > 0.0.
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?q={q_milk}&sort=default"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let default_q_ids = response_ids(&body);
    assert_eq!(default_q_ids.len(), 4);
    assert_eq!(
        default_q_ids[..2].iter().copied().collect::<HashSet<_>>(),
        HashSet::from([a.id, b.id])
    );
    let items_arr = body["items"].as_array().unwrap();
    assert!(items_arr[0]["rank"].as_f64().unwrap() > items_arr[2]["rank"].as_f64().unwrap());

    // 3–6. Остальные 4 сортировки с q (rank > 0.0) и без q (rank == 0.0).
    let expected_sorts = [
        ("due_asc", vec![b.id, c.id, a.id, d.id]),
        ("priority_desc", vec![b.id, d.id, c.id, a.id]),
        ("created_desc", vec![d.id, c.id, b.id, a.id]),
        ("updated_desc", vec![a.id, d.id, b.id, c.id]),
    ];
    for (sort, expected) in expected_sorts {
        let (status, with_q) = support::request(
            &app,
            Method::GET,
            &format!("/api/v1/search?q={q_milk}&sort={sort}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "sort={sort} with q: {with_q}");
        assert_eq!(response_ids(&with_q), expected, "sort={sort} with q");
        assert!(
            with_q["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["rank"].as_f64().unwrap_or(0.0) > 0.0),
            "rank must be > 0.0 for sort={sort} with q"
        );

        let (status, without_q) = support::request(
            &app,
            Method::GET,
            &format!("/api/v1/search?sort={sort}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "sort={sort} without q: {without_q}");
        assert_eq!(response_ids(&without_q), expected, "sort={sort} without q");
        assert!(
            without_q["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["rank"].as_f64() == Some(0.0)),
            "rank must be 0.0 for sort={sort} without q"
        );
    }

    // Контракт next_cursor на полной странице (items.len() == limit -> next_cursor.is_some()).
    let (status, page1) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?sort=priority_desc&limit=2",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page1}");
    assert_eq!(response_ids(&page1), vec![b.id, d.id]);
    let cursor1 = page1["next_cursor"]
        .as_str()
        .expect("full page must return next_cursor")
        .to_owned();

    let (status, page2) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?sort=priority_desc&limit=2&cursor={cursor1}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page2}");
    assert_eq!(response_ids(&page2), vec![c.id, a.id]);
    let cursor2 = page2["next_cursor"]
        .as_str()
        .expect("exact full final page must still return next_cursor")
        .to_owned();

    let (status, page3) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?sort=priority_desc&limit=2&cursor={cursor2}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page3}");
    assert!(response_ids(&page3).is_empty());
    assert!(page3["next_cursor"].is_null());

    // Legacy-курсор v0.3.2 (только {"rank","due","id"}, без sort и has_query) принимается в sort=default.
    let legacy_cursor = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({
            "rank": 0.0,
            "due": "2026-11-03T10:00:00Z",
            "id": nov3[1],
        }))
        .expect("legacy json"),
    );
    let (status, after_legacy) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?sort=default&cursor={legacy_cursor}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "legacy cursor failed: {after_legacy}"
    );
    assert_eq!(response_ids(&after_legacy), vec![a.id, d.id]);

    // Несовместимые курсоры -> 422 в JSON-конверте.
    // 1) sort не совпадает (priority_desc -> created_desc).
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?sort=created_desc&cursor={cursor1}"),
        Some(&token),
        None,
    )
    .await;
    assert_validation_error(status, &body, "mismatched cursor sort");

    // 2) has_query не совпадает: курсор от q=...&sort=default передан без q.
    let (status, q_page1) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?q={q_milk}&sort=default&limit=2"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{q_page1}");
    let q_cursor = q_page1["next_cursor"].as_str().expect("q cursor");

    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?sort=default&cursor={q_cursor}"),
        Some(&token),
        None,
    )
    .await;
    assert_validation_error(status, &body, "cursor with q used without q");

    // 3) has_query не совпадает в обратную сторону: курсор от sort=default без q передан с q.
    let (status, no_q_page1) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?sort=default&limit=2",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{no_q_page1}");
    let no_q_cursor = no_q_page1["next_cursor"].as_str().expect("no_q cursor");

    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?q={q_milk}&sort=default&cursor={no_q_cursor}"),
        Some(&token),
        None,
    )
    .await;
    assert_validation_error(status, &body, "cursor without q used with q");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_search_rejects_incompatible_and_invalid_params_with_422() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let now = Utc.with_ymd_and_hms(2026, 11, 2, 10, 0, 0).unwrap();
    let app = app_with_clock(&db.pool, now);

    let uid = household.owner_id;
    let long_q = "a".repeat(201);
    let eleven_tags = (1..=11)
        .map(|i| format!("tag=t{i}"))
        .collect::<Vec<_>>()
        .join("&");

    let invalid_queries = [
        "due=today&due_from=2026-12-01".to_owned(),
        "due=today&due_to=2026-12-02".to_owned(),
        format!("unassigned=true&assignee_user_id={uid}"),
        format!("mine_for={uid}&unassigned=true"),
        format!("mine_for={uid}&assignee_user_id={uid}"),
        format!("mine_for={uid}&list_kind=shopping"),
        "unassigned=yes".to_owned(),
        format!("q={long_q}"),
        eleven_tags,
        "sort=due_asc&sort=created_desc".to_owned(),
        "limit=5&limit=10".to_owned(),
        "list_kind=tasks&list_kind=shopping".to_owned(),
    ];

    for query in invalid_queries {
        let (status, body) = support::request(
            &app,
            Method::GET,
            &format!("/api/v1/search?{query}"),
            Some(&token),
            None,
        )
        .await;
        assert_validation_error(status, &body, &query);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_search_mine_for_uses_member_timezone() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner = household.owner();
    let token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;

    // У household пояс Europe/Moscow, у member — Asia/Vladivostok.
    sqlx::query("UPDATE users SET timezone = 'Asia/Vladivostok' WHERE id = $1")
        .bind(household.member_id)
        .execute(&db.pool)
        .await
        .expect("set member timezone");

    // 2026-11-02 18:00 UTC = 21:00 MSK (2 ноя) и 04:00 VLAT (3 ноя).
    let now = Utc.with_ymd_and_hms(2026, 11, 2, 18, 0, 0).unwrap();
    let app = app_with_clock(&db.pool, now);

    // Вседневная задача на 2 ноя: в Москве сегодня, во Владивостоке уже вчера.
    let mut nov2_all_day = support::new_item(household.tasks_list_id, "Задача на 2 ноября");
    nov2_all_day.due_date = NaiveDate::from_ymd_opt(2026, 11, 2);
    nov2_all_day.assignee_user_id = Some(household.member_id);
    let nov2_all_day = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        nov2_all_day,
    )
    .await;

    // Вседневная задача на 3 ноя: во Владивостоке сегодня (sort_due = 2026-11-02 14:00 UTC),
    // в Москве завтра (sort_due = 2026-11-02 21:00 UTC).
    let mut nov3_all_day = support::new_item(household.tasks_list_id, "Задача на 3 ноября");
    nov3_all_day.due_date = NaiveDate::from_ymd_opt(2026, 11, 3);
    nov3_all_day.assignee_user_id = Some(household.member_id);
    let nov3_all_day = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        nov3_all_day,
    )
    .await;

    // Задача со временем 16:00 UTC (19:00 MSK 2 ноя / 02:00 VLAT 3 ноя):
    // в VLAT sort_due(nov3_all_day) = 14:00 UTC < 16:00 UTC, поэтому nov3_all_day идёт ПЕРВОЙ;
    // в MSK sort_due(nov3_all_day) = 21:00 UTC > 16:00 UTC.
    let mut nov2_late_utc = support::new_item(household.tasks_list_id, "Задача в 16:00 UTC");
    nov2_late_utc.due_at = Some(Utc.with_ymd_and_hms(2026, 11, 2, 16, 0, 0).unwrap());
    let nov2_late_utc = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        nov2_late_utc,
    )
    .await;

    let member_id = household.member_id;

    // mine_for + due=today: границы today и sort_due вычисляются в Asia/Vladivostok.
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?mine_for={member_id}&due=today"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        response_ids(&body),
        vec![nov3_all_day.id, nov2_late_utc.id],
        "expected VLAT today bounds and VLAT sort_due ordering (nov3_all_day before nov2_late_utc)"
    );

    // Без mine_for используется пояс household (Europe/Moscow).
    let (status, body) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?due=today",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        response_ids(&body),
        vec![nov2_all_day.id, nov2_late_utc.id],
        "without mine_for household Europe/Moscow bounds must be used"
    );

    // mine_for + due_from/due_to (YYYY-MM-DD): 2026-11-03 в VLAT = [2026-11-02 14:00Z, 2026-11-03 14:00Z).
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?mine_for={member_id}&due_from=2026-11-03&due_to=2026-11-03"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        response_ids(&body),
        vec![nov3_all_day.id, nov2_late_utc.id],
        "due_from/due_to with mine_for must be interpreted in Asia/Vladivostok"
    );

    // Без mine_for: 2026-11-03 в MSK = [2026-11-02 21:00Z, 2026-11-03 21:00Z) -> только nov3_all_day.
    let (status, body) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?due_from=2026-11-03&due_to=2026-11-03",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(response_ids(&body), vec![nov3_all_day.id]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_ids_returns_sorted_ids_with_filters_and_exclusions() {
    use tasklerq::domain::bulk::MAX_BULK_ITEMS;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner = household.owner();
    let now = Utc::now();

    let mut mine_tagged = support::new_item(household.tasks_list_id, "Купить молоко");
    mine_tagged.assignee_user_id = Some(household.member_id);
    mine_tagged.tags = vec!["Дом".into()];
    let mine_tagged = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        mine_tagged,
    )
    .await;

    let mut shared_tagged = support::new_item(household.tasks_list_id, "Проверить молоко");
    shared_tagged.tags = vec!["дом".into()];
    let shared_tagged = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        shared_tagged,
    )
    .await;

    // Чужая задача не должна попадать в `AssigneeFilter::Mine`.
    let mut foreign_task = support::new_item(household.tasks_list_id, "Чужое молоко");
    foreign_task.assignee_user_id = Some(household.owner_id);
    foreign_task.tags = vec!["дом".into()];
    let foreign_task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        foreign_task,
    )
    .await;

    // Покупка с тем же текстом и тегом не попадает в `Mine`, но попадает в общий фильтр.
    let mut shopping_milk = support::new_item(household.shopping_list_id, "Молоко в магазине");
    shopping_milk.tags = vec!["дом".into()];
    let shopping_milk = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &owner,
        shopping_milk,
    )
    .await;

    // Негативные контрольные элементы: активная задача без «молоко» (с тегом «дом»)
    // и активная задача с «молоко» без тега «дом» не должны попадать ни в один из фильтров.
    let mut wrong_text_tagged = support::new_item(household.tasks_list_id, "Купить хлеб");
    wrong_text_tagged.assignee_user_id = Some(household.member_id);
    wrong_text_tagged.tags = vec!["дом".into()];
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        wrong_text_tagged,
    )
    .await;

    let mut matching_text_untagged =
        support::new_item(household.tasks_list_id, "Купить молоко без тега");
    matching_text_untagged.assignee_user_id = Some(household.member_id);
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        matching_text_untagged,
    )
    .await;

    // Удалённый элемент должен исключаться.
    let mut deleted_item = support::new_item(household.tasks_list_id, "Удалённое молоко");
    deleted_item.tags = vec!["дом".into()];
    let deleted_item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        deleted_item,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    items::soft_delete(
        &mut conn,
        household.household_id,
        &owner,
        deleted_item.id,
        now,
    )
    .await
    .expect("soft delete");

    // Элемент в архивном списке должен исключаться.
    let archived_list = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Tasks,
        "Архив задач",
        now,
    )
    .await
    .expect("create archived list");
    let mut archived_item = support::new_item(archived_list.id, "Архивное молоко");
    archived_item.tags = vec!["дом".into()];
    support::create_item(
        &db.pool,
        &household,
        archived_list.id,
        &owner,
        archived_item,
    )
    .await;
    sqlx::query("UPDATE lists SET is_archived = true WHERE id = $1")
        .bind(archived_list.id)
        .execute(&mut *conn)
        .await
        .expect("archive list");

    // Элемент в удалённом списке должен исключаться.
    let deleted_list = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Tasks,
        "Удалённый список",
        now,
    )
    .await
    .expect("create deleted list");
    let mut deleted_list_item = support::new_item(deleted_list.id, "Молоко из удалённого списка");
    deleted_list_item.tags = vec!["дом".into()];
    support::create_item(
        &db.pool,
        &household,
        deleted_list.id,
        &owner,
        deleted_list_item,
    )
    .await;
    lists::delete(
        &mut conn,
        household.household_id,
        deleted_list.id,
        true,
        now,
    )
    .await
    .expect("delete list");

    // Фильтр с `q` (через candidates CTE), `tags` и `AssigneeFilter::Mine`.
    let mine_spec = FilterSpec {
        q: Some("молоко".into()),
        tags: vec!["дом".into()],
        assignee: AssigneeFilter::Mine,
        ..FilterSpec::default()
    };
    let mine_ids = items::matching_ids(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &mine_spec,
        Some(household.member_id),
        MAX_BULK_ITEMS,
    )
    .await
    .expect("matching_ids with mine filter");
    let mut expected_mine = vec![mine_tagged.id, shared_tagged.id];
    expected_mine.sort_unstable();
    assert_eq!(mine_ids, expected_mine);

    // Общий фильтр по `q` и тегу: включает чужую задачу и покупку, но исключает удалённые/архивные.
    let all_milk_spec = FilterSpec {
        q: Some("молоко".into()),
        tags: vec!["дом".into()],
        ..FilterSpec::default()
    };
    let all_ids = items::matching_ids(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &all_milk_spec,
        None,
        MAX_BULK_ITEMS,
    )
    .await
    .expect("matching_ids with q and tags");
    let mut expected_all = vec![
        mine_tagged.id,
        shared_tagged.id,
        foreign_task.id,
        shopping_milk.id,
    ];
    expected_all.sort_unstable();
    assert_eq!(all_ids, expected_all);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_ids_enforces_limit_boundaries_and_validation() {
    use tasklerq::domain::bulk::MAX_BULK_ITEMS;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner = household.owner();
    let now = Utc::now();

    let mut conn = db.pool.acquire().await.expect("connection");

    // Невалидные границы limit: 0 и > MAX_BULK_ITEMS.
    let err = items::matching_ids(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &FilterSpec::default(),
        None,
        0,
    )
    .await
    .expect_err("limit 0 must fail");
    assert!(matches!(err, DomainError::Validation(_)));

    let err = items::matching_ids(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &FilterSpec::default(),
        None,
        MAX_BULK_ITEMS + 1,
    )
    .await
    .expect_err("limit > MAX_BULK_ITEMS must fail");
    assert!(matches!(err, DomainError::Validation(_)));

    // AssigneeFilter::Mine без viewer_user_id -> Validation.
    let mine_spec = FilterSpec {
        assignee: AssigneeFilter::Mine,
        ..FilterSpec::default()
    };
    let err = items::matching_ids(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &mine_spec,
        None,
        MAX_BULK_ITEMS,
    )
    .await
    .expect_err("mine without viewer_user_id must fail");
    assert!(matches!(err, DomainError::Validation(_)));

    // Создаём 3 задачи: ровно limit = 3 проходит.
    let mut created_ids = Vec::with_capacity(MAX_BULK_ITEMS + 1);
    for i in 0..3 {
        let item = support::create_item(
            &db.pool,
            &household,
            household.tasks_list_id,
            &owner,
            support::new_item(household.tasks_list_id, &format!("Задача {i}")),
        )
        .await;
        created_ids.push(item.id);
    }

    let got_3 = items::matching_ids(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &FilterSpec::default(),
        None,
        3,
    )
    .await
    .expect("exact limit=3 must succeed");
    let mut expected_3 = created_ids.clone();
    expected_3.sort_unstable();
    assert_eq!(got_3, expected_3);

    // 4-я задача -> при limit = 3 ошибка Validation.
    let fourth = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        support::new_item(household.tasks_list_id, "Задача 3"),
    )
    .await;
    created_ids.push(fourth.id);

    let err = items::matching_ids(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &FilterSpec::default(),
        None,
        3,
    )
    .await
    .expect_err("limit + 1 must fail");
    assert!(matches!(err, DomainError::Validation(_)));

    // Доводим до ровно MAX_BULK_ITEMS (100) элементов: должно пройти.
    for i in 4..MAX_BULK_ITEMS {
        let item = support::create_item(
            &db.pool,
            &household,
            household.tasks_list_id,
            &owner,
            support::new_item(household.tasks_list_id, &format!("Задача {i}")),
        )
        .await;
        created_ids.push(item.id);
    }

    let got_max = items::matching_ids(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &FilterSpec::default(),
        None,
        MAX_BULK_ITEMS,
    )
    .await
    .expect("exact MAX_BULK_ITEMS must succeed");
    created_ids.sort_unstable();
    assert_eq!(got_max, created_ids);
    assert_eq!(got_max.len(), MAX_BULK_ITEMS);

    // 101-й элемент -> при MAX_BULK_ITEMS возвращается Validation.
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        support::new_item(household.tasks_list_id, "Задача 100"),
    )
    .await;

    let err = items::matching_ids(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &FilterSpec::default(),
        None,
        MAX_BULK_ITEMS,
    )
    .await
    .expect_err("101 items with MAX_BULK_ITEMS must fail");
    assert!(matches!(err, DomainError::Validation(_)));
}
