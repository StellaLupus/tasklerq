//! Интеграционные тесты поиска.

use crate::support;

use std::collections::HashSet;

use chrono::{Duration, Utc};
use support::TestHousehold;
use support::telegram::{Harness, buttons};
use tasklerq::domain::error::DomainError;
use tasklerq::domain::models::{Actor, ItemStatus, ListKind, UserRole};
use tasklerq::domain::search::{SearchFilters, decode_cursor};
use tasklerq::storage::repositories::items;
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
        q: Some("молоко".into()),
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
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
        q: Some("скидку".into()),
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
        .await
        .expect("search by subtask");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![milk.id]
    );

    let filters = SearchFilters {
        tag: Some("дом".into()),
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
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
        list_id: Some(household.shopping_list_id),
        all_status: true,
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(&mut conn, household.household_id, "Europe/Moscow", &by_list)
        .await
        .expect("filter by list");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![assigned.id]
    );

    let by_assignee = SearchFilters {
        assignee_user_id: Some(household.member_id),
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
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
        &open_only,
    )
    .await
    .expect("open only");
    assert!(!hits.iter().any(|hit| hit.item.id == done.id));

    let all_status = SearchFilters {
        all_status: true,
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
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
        status: Some(ItemStatus::Done),
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        &done_only,
    )
    .await
    .expect("done only");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![done.id]
    );

    let due_range = SearchFilters {
        due_from: Some(Utc::now() - Duration::days(1)),
        due_to: Some(Utc::now() + Duration::days(3)),
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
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
        items::search(&mut conn, household.household_id, "Europe/Moscow", &invalid).await,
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
        mine_for: Some(household.member_id),
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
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
        mine_for: Some(household.member_id),
        limit: 1,
        ..SearchFilters::default()
    };
    let (first, next) = items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
        .await
        .expect("first page");
    assert_eq!(first.len(), 1);
    filters.cursor = Some(decode_cursor(&next.expect("next cursor")).expect("cursor decodes"));
    let (second, next) =
        items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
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
    let (third, next) = items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
        .await
        .expect("third page");
    assert!(third.is_empty());
    assert!(next.is_none());

    // Текстовый запрос (ветка с CTE кандидатов) вместе с mine_for: под запрос
    // подходят своя, общая и чужая задачи, но выдача оставляет только свои и
    // общие.
    let with_q = SearchFilters {
        q: Some("задача".into()),
        mine_for: Some(household.member_id),
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(&mut conn, household.household_id, "Europe/Moscow", &with_q)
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
        q: Some("задача".into()),
        mine_for: Some(household.member_id),
        limit: 1,
        ..SearchFilters::default()
    };
    let (first, next) = items::search(&mut conn, household.household_id, "Europe/Moscow", &with_q)
        .await
        .expect("first page with a query");
    assert_eq!(first.len(), 1);
    with_q.cursor = Some(decode_cursor(&next.expect("next cursor")).expect("cursor decodes"));
    let (second, next) = items::search(&mut conn, household.household_id, "Europe/Moscow", &with_q)
        .await
        .expect("second page with a query");
    assert_eq!(second.len(), 1);
    assert_eq!(
        HashSet::from([first[0].item.id, second[0].item.id]),
        HashSet::from([mine.id, shared.id]),
        "pages with a query must not repeat or lose tasks"
    );
    with_q.cursor = Some(decode_cursor(&next.expect("next cursor")).expect("cursor decodes"));
    let (third, next) = items::search(&mut conn, household.household_id, "Europe/Moscow", &with_q)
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
        let (hits, next) =
            items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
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
        q: Some("Скрытая".into()),
        all_status: true,
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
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
        q: Some("Удалённый".into()),
        all_status: true,
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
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
            due_from: parse_due_bound(Some(from), DueBound::From, timezone).expect("from"),
            due_to: parse_due_bound(Some(to), DueBound::To, timezone).expect("to"),
            ..SearchFilters::default()
        };
        (filters, household.household_id)
    };

    let (filters, household_id) = search("2026-11-02", "2026-11-02");
    let (hits, _) = items::search(&mut conn, household_id, "Europe/Moscow", &filters)
        .await
        .expect("search");
    let titles: Vec<_> = hits.iter().map(|hit| hit.item.title.as_str()).collect();
    assert_eq!(titles, ["Последняя секунда 2 ноября"]);

    let (filters, household_id) = search("2026-11-03", "2026-11-03");
    let (hits, _) = items::search(&mut conn, household_id, "Europe/Moscow", &filters)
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
            q: Some(query.into()),
            ..SearchFilters::default()
        };
        let result = items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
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
        q: Some(query.into()),
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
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
        q: Some("собрание".into()),
        ..SearchFilters::default()
    };
    let (hits, _) = items::search(&mut conn, household.household_id, "Europe/Moscow", &filters)
        .await
        .expect("search by event title");
    assert_eq!(
        hits.iter().map(|hit| hit.item.id).collect::<Vec<_>>(),
        vec![event.id]
    );
    assert_eq!(hits[0].list_kind, ListKind::Events);
}

// 0009-events 8.4: строка события в результатах поиска без отметки выполнения.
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

    bot.press("Поиск").await;
    bot.text("собрание").await;
    let labels: Vec<String> = buttons(&bot.screen())
        .into_iter()
        .map(|(label, _)| label)
        .filter(|label| label.contains("Родительское собрание"))
        .collect();
    assert_eq!(
        labels,
        vec!["Родительское собрание · Календарь".to_owned()],
        "an event row must not carry the open-task or done mark: {labels:?}"
    );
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
