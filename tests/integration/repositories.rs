//! Интеграционные тесты репозиториев и транзакций.

use crate::support;

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use tasklerq::config::TenancyMode;
use tasklerq::domain::error::DomainError;
use tasklerq::domain::identity::NewMember;
use tasklerq::domain::models::{
    Field, ItemPriority, ItemStatus, ListKind, RecurrenceFreq, SubtaskInput,
};
use tasklerq::storage::repositories::households::{self, NewOwner};
use tasklerq::storage::repositories::{items, lists, notifications, tags, users};
use uuid::Uuid;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_creation_creates_owner_and_default_lists() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let lists = lists::list(&mut conn, household.household_id)
        .await
        .expect("lists");
    assert_eq!(lists.len(), 3);
    assert!(
        lists
            .iter()
            .any(|list| list.kind == ListKind::Tasks && list.is_default)
    );
    assert!(
        lists
            .iter()
            .any(|list| list.kind == ListKind::Shopping && list.is_default)
    );
    assert!(
        lists
            .iter()
            .any(|list| list.kind == ListKind::Events && list.is_default)
    );

    let members = users::list_active(&mut conn, household.household_id)
        .await
        .expect("members");
    assert_eq!(members.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_ends_are_stored_read_and_patched() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();

    let start = Utc
        .with_ymd_and_hms(2026, 11, 10, 9, 0, 0)
        .single()
        .expect("start");
    let end = Utc
        .with_ymd_and_hms(2026, 11, 10, 11, 30, 0)
        .single()
        .expect("end");
    let mut timed = support::new_item(household.events_list_id, "Совещание");
    timed.due_at = Some(start);
    timed.end_at = Some(end);
    let timed = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &actor,
        timed,
    )
    .await;
    assert_eq!(timed.due_at, Some(start));
    assert_eq!(timed.end_at, Some(end));
    assert_eq!(timed.end_date, None);

    let mut conn = db.pool.acquire().await.expect("connection");
    let timed_read = items::get(&mut conn, household.household_id, timed.id)
        .await
        .expect("timed event");
    assert_eq!(timed_read.due_at, Some(start));
    assert_eq!(timed_read.end_at, Some(end));
    assert_eq!(timed_read.end_date, None);

    let first_day = NaiveDate::from_ymd_opt(2026, 11, 20).expect("first day");
    let last_day = NaiveDate::from_ymd_opt(2026, 11, 22).expect("last day");
    let mut all_day = support::new_item(household.events_list_id, "Поездка");
    all_day.due_date = Some(first_day);
    all_day.end_date = Some(last_day);
    let all_day = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &actor,
        all_day,
    )
    .await;
    assert_eq!(all_day.due_date, Some(first_day));
    assert_eq!(all_day.end_date, Some(last_day));
    assert_eq!(all_day.end_at, None);

    let all_day_read = items::get(&mut conn, household.household_id, all_day.id)
        .await
        .expect("all-day event");
    assert_eq!(all_day_read.due_date, Some(first_day));
    assert_eq!(all_day_read.end_date, Some(last_day));
    assert_eq!(all_day_read.end_at, None);

    let new_last_day = NaiveDate::from_ymd_opt(2026, 11, 23).expect("new last day");
    let patch = tasklerq::domain::models::ItemPatch {
        end_date: Field::Value(new_last_day),
        ..Default::default()
    };
    let all_day_updated = items::update(
        &mut conn,
        household.household_id,
        &actor,
        all_day.id,
        all_day.version,
        patch,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("move all-day end");
    assert_eq!(all_day_updated.end_date, Some(new_last_day));
    assert_eq!(all_day_updated.end_at, None);

    let patch = tasklerq::domain::models::ItemPatch {
        end_date: Field::Null,
        ..Default::default()
    };
    let all_day_cleared = items::update(
        &mut conn,
        household.household_id,
        &actor,
        all_day.id,
        all_day_updated.version,
        patch,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("clear all-day end");
    assert_eq!(all_day_cleared.end_date, None);
    assert_eq!(all_day_cleared.end_at, None);

    let both_ends = tasklerq::domain::models::ItemPatch {
        end_at: Field::Value(end),
        end_date: Field::Value(new_last_day),
        ..Default::default()
    };
    let error = items::update(
        &mut conn,
        household.household_id,
        &actor,
        all_day.id,
        all_day_cleared.version,
        both_ends,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect_err("end_at and end_date cannot be patched together");
    assert!(matches!(error, DomainError::Validation(_)), "{error:?}");

    let new_end = Utc
        .with_ymd_and_hms(2026, 11, 10, 12, 45, 0)
        .single()
        .expect("new end");
    let patch = tasklerq::domain::models::ItemPatch {
        end_at: Field::Value(new_end),
        ..Default::default()
    };
    let updated = items::update(
        &mut conn,
        household.household_id,
        &actor,
        timed.id,
        timed.version,
        patch,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("move end");
    assert_eq!(updated.end_at, Some(new_end));

    let patch = tasklerq::domain::models::ItemPatch {
        end_at: Field::Null,
        ..Default::default()
    };
    let cleared = items::update(
        &mut conn,
        household.household_id,
        &actor,
        timed.id,
        updated.version,
        patch,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("clear end");
    assert_eq!(cleared.end_at, None);
    assert_eq!(cleared.end_date, None);

    let cleared_read = items::get(&mut conn, household.household_id, timed.id)
        .await
        .expect("updated event");
    assert_eq!(cleared_read.end_at, None);
    assert_eq!(cleared_read.end_date, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transaction_rollback_leaves_no_household() {
    let db = support::db().await;
    let name = format!("Rollback {}", Uuid::now_v7());
    let mut tx = db.pool.begin().await.expect("transaction");

    let telegram_id = 7_000_000_001;
    let onboarded = households::onboard(
        &mut tx,
        TenancyMode::Multi,
        &name,
        "Europe/Moscow",
        NewOwner {
            member: NewMember {
                telegram_user_id: telegram_id,
                telegram_chat_id: telegram_id,
                display_name: "Rollback Owner".into(),
                username: None,
            },
            timezone: None,
        },
        Utc::now(),
    )
    .await
    .expect("household in transaction");
    tx.rollback().await.expect("rollback");

    let mut conn = db.pool.acquire().await.expect("connection");
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM households WHERE id = $1)")
        .bind(onboarded.household.id)
        .fetch_one(&mut *conn)
        .await
        .expect("query");
    assert!(!exists, "rolled back household must not be visible");

    let owner_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE telegram_user_id = $1)")
            .bind(telegram_id)
            .fetch_one(&mut *conn)
            .await
            .expect("query");
    assert!(!owner_exists, "rolled back owner must not be visible");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_limit_defaults_and_duplicate_names() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    for index in 0..17 {
        lists::create(
            &mut conn,
            household.household_id,
            if index % 2 == 0 {
                ListKind::Shopping
            } else {
                ListKind::Checklist
            },
            &format!("Список {index}"),
            Utc::now(),
        )
        .await
        .expect("list within limit");
    }

    let too_many = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Checklist,
        "Двадцать первый",
        Utc::now(),
    )
    .await
    .expect_err("21st list must be rejected");
    assert!(matches!(too_many, DomainError::Conflict { .. }));

    let default_list = lists::list(&mut conn, household.household_id)
        .await
        .expect("lists")
        .into_iter()
        .find(|list| list.is_default)
        .expect("default");
    let delete_default = lists::delete(
        &mut conn,
        household.household_id,
        default_list.id,
        true,
        Utc::now(),
    )
    .await
    .expect_err("default list cannot be deleted");
    assert!(matches!(delete_default, DomainError::Conflict { .. }));

    let archive_default = lists::update(
        &mut conn,
        household.household_id,
        default_list.id,
        None,
        Some(true),
        true,
        Utc::now(),
    )
    .await
    .expect_err("default list cannot be archived");
    assert!(matches!(archive_default, DomainError::Conflict { .. }));

    let renamed = lists::update(
        &mut conn,
        household.household_id,
        default_list.id,
        Some("Продукты"),
        None,
        false,
        Utc::now(),
    )
    .await
    .expect("default list can be renamed");
    assert_eq!(renamed.name, "Продукты");

    let duplicate = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Checklist,
        "продукты",
        Utc::now(),
    )
    .await
    .expect_err("duplicate name");
    assert!(matches!(duplicate, DomainError::Conflict { .. }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tags_are_reused_case_insensitively() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut item = support::new_item(household.tasks_list_id, "Задача с тегами");
    item.tags = vec!["Дом".into(), "дом".into(), "срочно".into()];

    let item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        item,
    )
    .await;
    assert_eq!(
        item.tags
            .iter()
            .map(|tag| tag.name.as_str())
            .collect::<Vec<_>>(),
        vec!["дом", "срочно"]
    );

    let mut second = support::new_item(household.tasks_list_id, "Вторая задача");
    second.tags = vec!["ДОМ".into()];
    let second = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.member(),
        second,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let tag_count: i64 = sqlx::query_scalar("SELECT count(*) FROM tags WHERE household_id = $1")
        .bind(household.household_id)
        .fetch_one(&mut *conn)
        .await
        .expect("tag count");
    assert_eq!(tag_count, 2);
    assert_eq!(second.tags.len(), 1);
    assert_eq!(second.tags[0].id, item.tags[0].id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subtask_progress_and_full_replacement() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut item = support::new_item(household.tasks_list_id, "Задача с подзадачами");
    item.priority = ItemPriority::High;
    item.subtasks = vec![
        SubtaskInput {
            title: "Первая".into(),
            status: Some(ItemStatus::Done),
        },
        SubtaskInput {
            title: "Вторая".into(),
            status: Some(ItemStatus::Open),
        },
    ];

    let item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        item,
    )
    .await;
    assert_eq!(item.subtask_progress(), (1, 2));

    let patch = tasklerq::domain::models::ItemPatch {
        subtasks: Some(vec![support::subtask("Только одна")]),
        ..Default::default()
    };
    let mut conn = db.pool.acquire().await.expect("connection");
    let updated = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        patch,
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("update");
    assert_eq!(updated.subtasks.len(), 1);
    assert_eq!(updated.subtasks[0].title, "Только одна");
    assert_eq!(updated.priority, ItemPriority::High);

    let tags = tags::item_tags(&mut conn, item.id).await.expect("tags");
    assert!(tags.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_list_creates_respect_the_limit() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;

    // 3 списка по умолчанию + 16 дополнительных = 19: до лимита один слот.
    for index in 0..16 {
        let mut conn = db.pool.acquire().await.expect("connection");
        lists::create(
            &mut conn,
            household.household_id,
            ListKind::Checklist,
            &format!("Список {index}"),
            Utc::now(),
        )
        .await
        .expect("fill lists");
    }

    // Восемь параллельных create в отдельных транзакциях: ровно один должен
    // пройти, остальные — упереться в лимит 20.
    let household_id = household.household_id;
    let mut handles = Vec::new();
    for index in 0..8 {
        let pool = db.pool.clone();
        handles.push(tokio::spawn(async move {
            let mut tx = pool.begin().await.expect("transaction");
            let result = lists::create(
                &mut tx,
                household_id,
                ListKind::Checklist,
                &format!("Гонка {index}"),
                Utc::now(),
            )
            .await;
            match result {
                Ok(list) => {
                    tx.commit().await.expect("commit");
                    Ok(list)
                }
                Err(error) => {
                    tx.rollback().await.expect("rollback");
                    Err(error)
                }
            }
        }));
    }

    let mut created = 0;
    let mut conflicts = 0;
    for handle in handles {
        match handle.await.expect("join") {
            Ok(_) => created += 1,
            Err(DomainError::Conflict { .. }) => conflicts += 1,
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
    assert_eq!(created, 1, "only one create must fit the last slot");
    assert_eq!(conflicts, 7);

    let mut conn = db.pool.acquire().await.expect("connection");
    let all = lists::list(&mut conn, household.household_id)
        .await
        .expect("lists");
    assert_eq!(
        all.len(),
        usize::try_from(lists::MAX_LISTS).expect("limit as usize")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_list_creation_respects_the_limit() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    // Три списка по умолчанию + 16 = 19: остаётся ровно одно место.
    for index in 0..16 {
        lists::create(
            &mut conn,
            household.household_id,
            ListKind::Shopping,
            &format!("Список {index}"),
            Utc::now(),
        )
        .await
        .expect("list within limit");
    }
    drop(conn);

    // Транзакция A занимает последнее место и пока не коммитится.
    let mut first = db.pool.begin().await.expect("transaction");
    lists::create(
        &mut first,
        household.household_id,
        ListKind::Shopping,
        "Гонка A",
        Utc::now(),
    )
    .await
    .expect("first create takes the last slot");

    // Транзакция B стартует параллельно и не видит незакоммиченный список A.
    let pool = db.pool.clone();
    let household_id = household.household_id;
    let second = tokio::spawn(async move {
        let mut tx = pool.begin().await.expect("transaction");
        let result = lists::create(
            &mut tx,
            household_id,
            ListKind::Shopping,
            "Гонка B",
            Utc::now(),
        )
        .await;
        if result.is_ok() {
            tx.commit().await.expect("commit");
        }
        result
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    first.commit().await.expect("commit");

    let second = second.await.expect("task");
    assert!(
        matches!(second, Err(DomainError::Conflict { .. })),
        "second concurrent create must be rejected, got {second:?}"
    );

    let mut conn = db.pool.acquire().await.expect("connection");
    let total = lists::list(&mut conn, household.household_id)
        .await
        .expect("lists")
        .len();
    assert_eq!(total, 20);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_hydration_keeps_tags_and_subtasks_per_item() {
    use tasklerq::domain::search::SearchFilters;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;

    let fixtures: [(&str, &[&str], &[&str]); 3] = [
        ("Первая", &["b-тег", "a-тег"], &["шаг 1", "шаг 2"]),
        ("Вторая", &[], &[]),
        ("Третья", &["c-тег"], &["единственный шаг"]),
    ];
    for (title, tags, steps) in fixtures {
        let mut item = support::new_item(household.tasks_list_id, title);
        item.tags = tags.iter().map(|tag| (*tag).to_owned()).collect();
        item.subtasks = steps.iter().map(|step| support::subtask(step)).collect();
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
    let summarize = |items: &[tasklerq::domain::models::Item]| {
        let mut summary: Vec<(String, Vec<String>, Vec<String>)> = items
            .iter()
            .map(|item| {
                (
                    item.title.clone(),
                    item.tags.iter().map(|tag| tag.name.clone()).collect(),
                    item.subtasks
                        .iter()
                        .map(|subtask| subtask.title.clone())
                        .collect(),
                )
            })
            .collect();
        summary.sort();
        summary
    };
    let expected = vec![
        (
            "Вторая".to_owned(),
            Vec::<String>::new(),
            Vec::<String>::new(),
        ),
        (
            "Первая".to_owned(),
            vec!["a-тег".to_owned(), "b-тег".to_owned()],
            vec!["шаг 1".to_owned(), "шаг 2".to_owned()],
        ),
        (
            "Третья".to_owned(),
            vec!["c-тег".to_owned()],
            vec!["единственный шаг".to_owned()],
        ),
    ];

    let listed = items::list_by_list(&mut conn, household.household_id, household.tasks_list_id)
        .await
        .expect("list");
    assert_eq!(summarize(&listed), expected);

    let (snapshot, _) = items::snapshot(&mut conn, household.household_id, None)
        .await
        .expect("snapshot");
    assert_eq!(summarize(&snapshot), expected);

    let (hits, _) = items::search(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        Utc::now(),
        &SearchFilters::default(),
    )
    .await
    .expect("search");
    let found: Vec<_> = hits.into_iter().map(|hit| hit.item).collect();
    assert_eq!(summarize(&found), expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_counts_use_local_today_and_completion_events() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let tz = chrono_tz::Tz::Asia__Vladivostok;
    let now = tz
        .with_ymd_and_hms(2027, 3, 16, 1, 0, 0)
        .single()
        .expect("local now")
        .with_timezone(&Utc);
    let today = NaiveDate::from_ymd_opt(2027, 3, 16).expect("today");
    let yesterday = NaiveDate::from_ymd_opt(2027, 3, 15).expect("yesterday");
    let tomorrow = NaiveDate::from_ymd_opt(2027, 3, 17).expect("tomorrow");

    let mut later_today = support::new_item(household.tasks_list_id, "Сегодня позже");
    later_today.due_at = Some(
        tz.with_ymd_and_hms(2027, 3, 16, 2, 0, 0)
            .single()
            .expect("timed due")
            .with_timezone(&Utc),
    );
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        later_today,
    )
    .await;
    let mut today_without_time = support::new_item(household.tasks_list_id, "Сегодня без времени");
    today_without_time.due_date = Some(today);
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        today_without_time,
    )
    .await;
    let mut overdue = support::new_item(household.tasks_list_id, "Вчера");
    overdue.due_date = Some(yesterday);
    let overdue = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        overdue,
    )
    .await;
    let mut later = support::new_item(household.tasks_list_id, "Завтра");
    later.due_date = Some(tomorrow);
    support::create_item(&db.pool, &household, household.tasks_list_id, &actor, later).await;

    let mut recurring = support::new_item(household.tasks_list_id, "Полить цветы");
    recurring.due_date = Some(today);
    recurring.recurrence = Some(tasklerq::domain::models::RecurrenceInput {
        freq: RecurrenceFreq::Daily,
        interval: Some(1),
        byweekday: Vec::new(),
        until: None,
        timezone: Some("Asia/Vladivostok".into()),
        anchor_date: None,
        month_rule: None,
    });
    let recurring = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        recurring,
    )
    .await;

    support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        support::new_item(household.shopping_list_id, "Молоко"),
    )
    .await;
    let shopping_done = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        support::new_item(household.shopping_list_id, "Хлеб"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    items::complete(
        &mut conn,
        household.household_id,
        &actor,
        overdue.id,
        Some(overdue.version),
        "Asia/Vladivostok",
        now,
    )
    .await
    .expect("complete a task");
    items::complete(
        &mut conn,
        household.household_id,
        &actor,
        recurring.id,
        Some(recurring.version),
        "Asia/Vladivostok",
        now,
    )
    .await
    .expect("complete a recurring task");
    items::complete(
        &mut conn,
        household.household_id,
        &actor,
        shopping_done.id,
        Some(shopping_done.version),
        "Asia/Vladivostok",
        now,
    )
    .await
    .expect("complete a shopping item");

    let counts = items::menu_counts(&mut conn, household.household_id, "Asia/Vladivostok", now)
        .await
        .expect("menu counts");

    // Открыты: две задачи на сегодня, завтра и повторяющаяся (она осталась
    // открытой со следующим вхождением).
    assert_eq!(counts.open_tasks, 4);
    assert_eq!(counts.overdue_tasks, 0);
    assert_eq!(counts.due_today_tasks, 2);
    assert_eq!(counts.open_shopping, 1);
    assert_eq!(
        counts.done_today, 2,
        "only task completion events count, recurring ones too"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_counts_do_not_count_event_lists_as_shopping() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let now = Utc::now();

    support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        support::new_item(household.shopping_list_id, "Молоко"),
    )
    .await;

    let mut event = support::new_item(household.events_list_id, "Встреча");
    event.due_date = Some(NaiveDate::from_ymd_opt(2027, 3, 16).expect("event date"));
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &actor,
        event,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let counts = items::menu_counts(&mut conn, household.household_id, "Europe/Moscow", now)
        .await
        .expect("menu counts");

    assert_eq!(counts.open_tasks, 0);
    assert_eq!(
        counts.open_shopping, 1,
        "an open event must not count as a shopping item"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_counts_include_all_day_and_ongoing_events_today() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let moscow = chrono_tz::Europe::Moscow;
    let today = NaiveDate::from_ymd_opt(2027, 3, 16).expect("today");
    let yesterday = today.pred_opt().expect("yesterday");
    let tomorrow = today.succ_opt().expect("tomorrow");
    let now = moscow
        .with_ymd_and_hms(2027, 3, 16, 10, 0, 0)
        .single()
        .expect("local now")
        .with_timezone(&Utc);

    let mut all_day = support::new_item(household.events_list_id, "Весь день");
    all_day.due_date = Some(today);
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &actor,
        all_day,
    )
    .await;

    let mut ongoing = support::new_item(household.events_list_id, "Идёт со вчера");
    ongoing.due_date = Some(yesterday);
    ongoing.end_date = Some(today);
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &actor,
        ongoing,
    )
    .await;

    let mut past = support::new_item(household.events_list_id, "Прошлое");
    past.due_date = Some(yesterday);
    support::create_item(&db.pool, &household, household.events_list_id, &actor, past).await;

    let mut future = support::new_item(household.events_list_id, "Будущее");
    future.due_date = Some(tomorrow);
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &actor,
        future,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let counts = items::menu_counts(&mut conn, household.household_id, "Europe/Moscow", now)
        .await
        .expect("menu counts");

    assert_eq!(
        counts.due_today_tasks, 2,
        "an all-day event and an event started yesterday and still running count; \
         a past and a future event do not"
    );
    assert_eq!(counts.overdue_tasks, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_counters_skip_events_older_than_the_sql_prefilter() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let moscow = chrono_tz::Europe::Moscow;
    let today = NaiveDate::from_ymd_opt(2027, 3, 16).expect("today");
    let now = moscow
        .with_ymd_and_hms(2027, 3, 16, 10, 0, 0)
        .single()
        .expect("local now")
        .with_timezone(&Utc);

    let mut ancient = support::new_item(household.events_list_id, "Давнее");
    ancient.due_date = Some(today - Duration::days(7));
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &actor,
        ancient,
    )
    .await;

    let mut current = support::new_item(household.events_list_id, "Сегодня");
    current.due_date = Some(today);
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &actor,
        current,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let counts = items::menu_counts(&mut conn, household.household_id, "Europe/Moscow", now)
        .await
        .expect("menu counts");
    assert_eq!(
        counts.due_today_tasks, 1,
        "an event a week in the past must not affect today's counter"
    );

    let by_list =
        items::open_event_counts_by_list(&mut conn, household.household_id, "Europe/Moscow", now)
            .await
            .expect("event counts");
    assert_eq!(
        by_list.get(&household.events_list_id),
        Some(&1),
        "a week-old event must not be counted in «Все списки»"
    );
}

// 0018-shared-tasks 2.1: считаются свои и общие открытые задачи в видимых
// списках задач; чужие, закрытые, удалённые, в архивных/удалённых списках и
// элементы списков других видов — нет.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_mine_tasks_counts_open_own_and_shared_tasks_in_visible_task_lists() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner = household.owner();

    let mut mine = support::new_item(household.tasks_list_id, "Моя задача");
    mine.assignee_user_id = Some(household.member_id);
    support::create_item(&db.pool, &household, household.tasks_list_id, &owner, mine).await;

    // Общая задача без исполнителя считается каждому участнику.
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        support::new_item(household.tasks_list_id, "Общая задача"),
    )
    .await;

    let mut done = support::new_item(household.tasks_list_id, "Выполненная");
    done.assignee_user_id = Some(household.member_id);
    let done =
        support::create_item(&db.pool, &household, household.tasks_list_id, &owner, done).await;

    let mut other = support::new_item(household.tasks_list_id, "Чужая");
    other.assignee_user_id = Some(household.owner_id);
    support::create_item(&db.pool, &household, household.tasks_list_id, &owner, other).await;

    let deleted = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &owner,
        support::new_item(household.tasks_list_id, "Удалённая общая"),
    )
    .await;

    let mut shopping = support::new_item(household.shopping_list_id, "Покупка");
    shopping.assignee_user_id = Some(household.member_id);
    support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &owner,
        shopping,
    )
    .await;
    support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &owner,
        support::new_item(household.shopping_list_id, "Общая покупка"),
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
    let archived = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Tasks,
        "Архив",
        Utc::now(),
    )
    .await
    .expect("archive list");
    let removed = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Tasks,
        "Удалённый список",
        Utc::now(),
    )
    .await
    .expect("removed list");
    let mut archived_item = support::new_item(archived.id, "В архиве");
    archived_item.assignee_user_id = Some(household.member_id);
    let mut removed_item = support::new_item(removed.id, "В удалённом списке");
    removed_item.assignee_user_id = Some(household.member_id);
    drop(conn);

    support::create_item(&db.pool, &household, archived.id, &owner, archived_item).await;
    support::create_item(&db.pool, &household, removed.id, &owner, removed_item).await;
    support::create_item(
        &db.pool,
        &household,
        removed.id,
        &owner,
        support::new_item(removed.id, "Общая в удалённом списке"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    items::complete(
        &mut conn,
        household.household_id,
        &owner,
        done.id,
        Some(done.version),
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("complete an assigned task");
    items::soft_delete(
        &mut conn,
        household.household_id,
        &owner,
        deleted.id,
        Utc::now(),
    )
    .await
    .expect("delete a shared task");
    lists::update(
        &mut conn,
        household.household_id,
        archived.id,
        None,
        Some(true),
        true,
        Utc::now(),
    )
    .await
    .expect("archive the list");
    lists::delete(
        &mut conn,
        household.household_id,
        removed.id,
        true,
        Utc::now(),
    )
    .await
    .expect("delete the list");

    let count = items::open_mine_tasks(&mut conn, household.household_id, household.member_id)
        .await
        .expect("mine count");
    assert_eq!(
        count, 2,
        "the open own task and the shared task in visible tasks lists count"
    );

    let owner_count = items::open_mine_tasks(&mut conn, household.household_id, household.owner_id)
        .await
        .expect("owner mine count");
    assert_eq!(
        owner_count, 2,
        "the owner sees their own task and the shared one, not the member's"
    );
}

/// Чат пользователя: у owner и member одного household чаты разные.
async fn chat_of(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT telegram_chat_id FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("chat id")
}

/// Строка outbox доставленного сообщения: как после отметки `sent`
/// (`src/telegram/outbox.rs`), с `message_id` и `sent_at`.
async fn insert_sent_outbox(pool: &PgPool, chat: i64, message_id: i64, now: DateTime<Utc>) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload, status, message_id, sent_at, created_at)
         VALUES ($1, 'message', '{}'::jsonb, 'sent', $2, $3, $3)
         RETURNING seq",
    )
    .bind(chat)
    .bind(message_id)
    .bind(now)
    .fetch_one(pool)
    .await
    .expect("outbox row")
}

/// Передать доставку в outbox, как это делает доставка уведомления.
async fn link_delivery(pool: &PgPool, id: Uuid, seq: i64) {
    sqlx::query(
        "UPDATE notification_deliveries SET status = 'sent', outbox_seq = $2 WHERE id = $1",
    )
    .bind(id)
    .bind(seq)
    .execute(pool)
    .await
    .expect("link delivery");
}

/// Отметка уборки, статус и ссылка на outbox записи доставки.
async fn delivery_dismissal(
    pool: &PgPool,
    id: Uuid,
) -> (Option<DateTime<Utc>>, String, Option<i64>) {
    sqlx::query_as(
        "SELECT dismissed_at, status::text, outbox_seq FROM notification_deliveries WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("delivery")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mark_dismissed_marks_the_delivery_of_a_single_notice() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Позвонить в поликлинику"),
    )
    .await;
    let chat = chat_of(&db.pool, household.owner_id).await;
    let now = support::utc(2026, 11, 20, 9, 0);
    let seq = insert_sent_outbox(&db.pool, chat, 101, now).await;
    let delivery = support::notifications::insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        item.id,
        "reminder",
        "2026-11-20T09:00:00Z",
        now,
        false,
    )
    .await;
    link_delivery(&db.pool, delivery, seq).await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let marked = notifications::mark_dismissed(&mut conn, chat, 101, now)
        .await
        .expect("mark dismissed");
    assert_eq!(marked, 1);
    let (dismissed_at, status, outbox_seq) = delivery_dismissal(&db.pool, delivery).await;
    assert_eq!(dismissed_at, Some(now));
    assert_eq!(status, "sent", "статус доставки не меняется");
    assert_eq!(outbox_seq, Some(seq), "ссылка на outbox не меняется");

    // Повторный вызов с другим временем не перезаписывает первую отметку.
    let later = now + Duration::hours(1);
    let again = notifications::mark_dismissed(&mut conn, chat, 101, later)
        .await
        .expect("repeat mark");
    assert_eq!(again, 0);
    let (dismissed_at, ..) = delivery_dismissal(&db.pool, delivery).await;
    assert_eq!(dismissed_at, Some(now), "первая отметка сохраняется");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mark_dismissed_marks_every_block_of_a_batch_message() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let chat = chat_of(&db.pool, household.owner_id).await;
    let now = support::utc(2026, 11, 20, 8, 0);

    let mut deliveries = Vec::new();
    for title in ["Первая", "Вторая", "Третья"] {
        let item = support::create_item(
            &db.pool,
            &household,
            household.tasks_list_id,
            &household.owner(),
            support::new_item(household.tasks_list_id, title),
        )
        .await;
        let id = support::notifications::insert_delivery(
            &db.pool,
            household.household_id,
            household.owner_id,
            item.id,
            "reminder",
            title,
            now,
            false,
        )
        .await;
        deliveries.push(id);
    }
    // Сводное сообщение: одна строка outbox, все блоки делят её seq.
    let seq = insert_sent_outbox(&db.pool, chat, 202, now).await;
    for id in &deliveries {
        link_delivery(&db.pool, *id, seq).await;
    }

    let mut conn = db.pool.acquire().await.expect("connection");
    let marked = notifications::mark_dismissed(&mut conn, chat, 202, now)
        .await
        .expect("mark dismissed");
    assert_eq!(marked, 3);
    for id in deliveries {
        let (dismissed_at, status, outbox_seq) = delivery_dismissal(&db.pool, id).await;
        assert_eq!(dismissed_at, Some(now));
        assert_eq!(status, "sent");
        assert_eq!(outbox_seq, Some(seq));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mark_dismissed_leaves_other_chats_and_messages_untouched() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let owner_chat = chat_of(&db.pool, household.owner_id).await;
    let member_chat = chat_of(&db.pool, household.member_id).await;
    let now = support::utc(2026, 11, 20, 9, 0);

    let item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Своя задача"),
    )
    .await;
    let other_item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Другая задача"),
    )
    .await;

    // Целевое сообщение: чат owner, message_id 303.
    let seq = insert_sent_outbox(&db.pool, owner_chat, 303, now).await;
    let target = support::notifications::insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        item.id,
        "reminder",
        "target",
        now,
        false,
    )
    .await;
    link_delivery(&db.pool, target, seq).await;

    // Чужой чат с тем же message_id.
    let foreign_seq = insert_sent_outbox(&db.pool, member_chat, 303, now).await;
    let foreign = support::notifications::insert_delivery(
        &db.pool,
        household.household_id,
        household.member_id,
        item.id,
        "reminder",
        "foreign",
        now,
        false,
    )
    .await;
    link_delivery(&db.pool, foreign, foreign_seq).await;

    // Другое сообщение в том же чате.
    let other_seq = insert_sent_outbox(&db.pool, owner_chat, 304, now).await;
    let other = support::notifications::insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        other_item.id,
        "reminder",
        "other",
        now,
        false,
    )
    .await;
    link_delivery(&db.pool, other, other_seq).await;

    // Доставка без строки outbox: сообщение ещё не передавалось.
    let unlinked = support::notifications::insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        item.id,
        "reminder",
        "unlinked",
        now,
        false,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let marked = notifications::mark_dismissed(&mut conn, owner_chat, 303, now)
        .await
        .expect("mark dismissed");
    assert_eq!(marked, 1);
    let (dismissed_at, ..) = delivery_dismissal(&db.pool, target).await;
    assert_eq!(dismissed_at, Some(now));
    for id in [foreign, other, unlinked] {
        let (dismissed_at, ..) = delivery_dismissal(&db.pool, id).await;
        assert_eq!(dismissed_at, None, "чужие записи не задеты");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_views_crud_isolation_limits_and_stale_refs() {
    use tasklerq::domain::search::{AssigneeFilter, FilterSpec, SavedViewScope};
    use tasklerq::storage::repositories::saved_views;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let other_household = support::create_household(&db.pool).await;
    let now = support::utc(2026, 11, 20, 10, 0);
    let later = now + Duration::minutes(5);
    let mut conn = db.pool.acquire().await.expect("connection");

    // Валидация пары (scope, owner_user_id) и неактивного владельца.
    let err = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        Some(household.owner_id),
        "Неверный",
        FilterSpec::default(),
        now,
    )
    .await
    .expect_err("household view with owner_user_id must fail");
    assert!(matches!(err, DomainError::Validation(_)), "{err:?}");

    let err = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        None,
        "Без владельца",
        FilterSpec::default(),
        now,
    )
    .await
    .expect_err("personal view without owner_user_id must fail");
    assert!(matches!(err, DomainError::Validation(_)), "{err:?}");

    let err = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(Uuid::now_v7()),
        "Пропавший владелец",
        FilterSpec::default(),
        now,
    )
    .await
    .expect_err("missing owner must return Validation, not NotFound");
    assert!(matches!(err, DomainError::Validation(_)), "{err:?}");

    let err = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(other_household.owner_id),
        "Владелец из другого household",
        FilterSpec::default(),
        now,
    )
    .await
    .expect_err("foreign owner must return Validation");
    assert!(matches!(err, DomainError::Validation(_)), "{err:?}");

    // Валидация ссылок в filter при записи.
    let err = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "Несовпадение типа",
        FilterSpec {
            list_id: Some(household.shopping_list_id),
            list_kind: Some(ListKind::Tasks),
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect_err("list_kind mismatch must fail");
    assert!(matches!(err, DomainError::Validation(_)), "{err:?}");

    let err = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "Чужой исполнитель",
        FilterSpec {
            assignee: AssigneeFilter::User(other_household.owner_id),
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect_err("foreign assignee must fail");
    assert!(matches!(err, DomainError::Validation(_)), "{err:?}");

    // Создание семейного и личных видов + нормализация имени и дубликаты.
    let hh_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "  Дача  ",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("create household view");
    assert_eq!(hh_view.name, "Дача");
    assert_eq!(hh_view.scope, SavedViewScope::Household);
    assert_eq!(hh_view.owner_user_id, None);

    let dup_hh = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "дача",
        FilterSpec::default(),
        now,
    )
    .await
    .expect_err("duplicate household view name must conflict");
    assert!(matches!(dup_hh, DomainError::Conflict { .. }), "{dup_hh:?}");

    // То же имя в personal-области допускается, но дубликат в personal — Conflict.
    let owner_personal = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(household.owner_id),
        "Дача",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("create owner personal view");

    let dup_personal = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(household.owner_id),
        "ДАЧА",
        FilterSpec::default(),
        now,
    )
    .await
    .expect_err("duplicate personal view name must conflict");
    assert!(
        matches!(dup_personal, DomainError::Conflict { .. }),
        "{dup_personal:?}"
    );

    let member_personal = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(household.member_id),
        "Работа",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("create member personal view");

    // Порядок list_for_user: household раньше personal.
    let for_owner =
        saved_views::list_for_user(&mut conn, household.household_id, household.owner_id)
            .await
            .expect("list for owner");
    assert_eq!(
        for_owner.iter().map(|v| v.id).collect::<Vec<_>>(),
        vec![hh_view.id, owner_personal.id]
    );

    let only_hh = saved_views::list_household(&mut conn, household.household_id)
        .await
        .expect("list household");
    assert_eq!(
        only_hh.iter().map(|v| v.id).collect::<Vec<_>>(),
        vec![hh_view.id]
    );

    // Изоляция personal и другого household -> NotFound.
    assert!(matches!(
        saved_views::get_visible(&mut conn, household.household_id, owner_personal.id, None).await,
        Err(DomainError::NotFound)
    ));
    assert!(matches!(
        saved_views::get_visible(
            &mut conn,
            household.household_id,
            owner_personal.id,
            Some(household.member_id),
        )
        .await,
        Err(DomainError::NotFound)
    ));
    assert!(matches!(
        saved_views::get_visible(
            &mut conn,
            other_household.household_id,
            hh_view.id,
            Some(other_household.owner_id),
        )
        .await,
        Err(DomainError::NotFound)
    ));
    assert!(matches!(
        saved_views::update(
            &mut conn,
            household.household_id,
            owner_personal.id,
            Some(household.member_id),
            Some("Взлом"),
            None,
            later,
        )
        .await,
        Err(DomainError::NotFound)
    ));
    assert!(matches!(
        saved_views::delete(
            &mut conn,
            household.household_id,
            owner_personal.id,
            Some(household.member_id),
        )
        .await,
        Err(DomainError::NotFound)
    ));
    assert!(matches!(
        saved_views::update(
            &mut conn,
            other_household.household_id,
            hh_view.id,
            Some(other_household.owner_id),
            Some("Чужой update"),
            None,
            later,
        )
        .await,
        Err(DomainError::NotFound)
    ));
    assert!(matches!(
        saved_views::delete(
            &mut conn,
            other_household.household_id,
            hh_view.id,
            Some(other_household.owner_id),
        )
        .await,
        Err(DomainError::NotFound)
    ));

    // Мягкое чтение, переименование при архивном списке и describe_stale_refs.
    let custom_list = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Tasks,
        "Ремонт",
        now,
    )
    .await
    .expect("create custom list");
    let tracked_filter = FilterSpec {
        list_id: Some(custom_list.id),
        list_kind: Some(ListKind::Tasks),
        assignee: AssigneeFilter::User(household.member_id),
        ..FilterSpec::default()
    };
    let tracked = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "Ремонт Пети",
        tracked_filter.clone(),
        now,
    )
    .await
    .expect("create tracked view");

    let refs = saved_views::describe_stale_refs(&mut conn, household.household_id, &tracked.filter)
        .await
        .expect("describe refs");
    assert!(refs.is_empty());

    lists::update(
        &mut conn,
        household.household_id,
        custom_list.id,
        None,
        Some(true),
        true,
        later,
    )
    .await
    .expect("archive list");

    let loaded = saved_views::get_visible(&mut conn, household.household_id, tracked.id, None)
        .await
        .expect("stale view remains readable");
    assert_eq!(loaded.filter.list_id, Some(custom_list.id));

    let stale = saved_views::describe_stale_refs(&mut conn, household.household_id, &loaded.filter)
        .await
        .expect("describe stale refs");
    assert!(stale.list_unavailable);
    assert!(!stale.assignee_unavailable);
    assert!(!stale.is_empty());

    // Переименование в уже занятое имя в той же области -> Conflict.
    let rename_conflict = saved_views::update(
        &mut conn,
        household.household_id,
        tracked.id,
        None,
        Some("дача"),
        None,
        later,
    )
    .await
    .expect_err("rename to duplicate name must conflict");
    assert!(
        matches!(rename_conflict, DomainError::Conflict { .. }),
        "{rename_conflict:?}"
    );

    // Переименование без filter не перезаписывает filter_json (сохраняет будущие поля JSONB).
    sqlx::query(
        "UPDATE saved_views
         SET filter_json = filter_json || '{\"future_flag\": true}'::jsonb
         WHERE id = $1",
    )
    .bind(tracked.id)
    .execute(&mut *conn)
    .await
    .expect("inject future jsonb field");

    // Переименование без filter проходит, а обновление с тем же устаревшим filter — нет.
    let renamed = saved_views::update(
        &mut conn,
        household.household_id,
        tracked.id,
        None,
        Some("Архивный ремонт"),
        None,
        later,
    )
    .await
    .expect("rename with stale filter must succeed");
    assert_eq!(renamed.name, "Архивный ремонт");
    assert_eq!(renamed.updated_at, later);

    let future_flag: Option<bool> = sqlx::query_scalar(
        "SELECT (filter_json->>'future_flag')::boolean FROM saved_views WHERE id = $1",
    )
    .bind(tracked.id)
    .fetch_one(&mut *conn)
    .await
    .expect("check future jsonb field");
    assert_eq!(
        future_flag,
        Some(true),
        "rename without filter must preserve unknown JSONB fields"
    );

    // Пустой update (name: None, filter: None) возвращает текущий вид без лишнего UPDATE.
    let noop = saved_views::update(
        &mut conn,
        household.household_id,
        tracked.id,
        None,
        None,
        None,
        later + Duration::minutes(10),
    )
    .await
    .expect("noop update");
    assert_eq!(noop.updated_at, later);

    let bad_filter_update = saved_views::update(
        &mut conn,
        household.household_id,
        tracked.id,
        None,
        None,
        Some(tracked_filter),
        later,
    )
    .await
    .expect_err("updating filter with archived list must fail");
    assert!(
        matches!(bad_filter_update, DomainError::Validation(_)),
        "{bad_filter_update:?}"
    );

    // Лимит 20 видов в области (уже есть 2 household-вида: hh_view и tracked).
    for idx in 2..saved_views::MAX_SAVED_VIEWS_PER_SCOPE {
        saved_views::create(
            &mut conn,
            household.household_id,
            SavedViewScope::Household,
            None,
            &format!("Вид {idx}"),
            FilterSpec::default(),
            now,
        )
        .await
        .expect("within limit");
    }
    let over_limit = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "Двадцать первый",
        FilterSpec::default(),
        now,
    )
    .await
    .expect_err("21st view in scope must conflict");
    assert!(
        matches!(over_limit, DomainError::Conflict { .. }),
        "{over_limit:?}"
    );

    // Лимит 20 видов в области personal (у владельца уже есть 1 личный вид).
    for idx in 1..saved_views::MAX_SAVED_VIEWS_PER_SCOPE {
        saved_views::create(
            &mut conn,
            household.household_id,
            SavedViewScope::Personal,
            Some(household.owner_id),
            &format!("Личный {idx}"),
            FilterSpec::default(),
            now,
        )
        .await
        .expect("personal within limit");
    }
    let over_personal_limit = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(household.owner_id),
        "Двадцать первый личный",
        FilterSpec::default(),
        now,
    )
    .await
    .expect_err("21st personal view must conflict");
    assert!(
        matches!(over_personal_limit, DomainError::Conflict { .. }),
        "{over_personal_limit:?}"
    );

    // Удаление вида.
    saved_views::delete(
        &mut conn,
        household.household_id,
        member_personal.id,
        Some(household.member_id),
    )
    .await
    .expect("delete personal view");
    assert!(matches!(
        saved_views::delete(
            &mut conn,
            household.household_id,
            member_personal.id,
            Some(household.member_id),
        )
        .await,
        Err(DomainError::NotFound)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn members_detach_deletes_personal_views_and_keeps_household_views() {
    use tasklerq::domain::models::{Actor, UserRole};
    use tasklerq::domain::search::{AssigneeFilter, FilterSpec, SavedViewScope};
    use tasklerq::storage::repositories::{members, saved_views};

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = support::utc(2026, 11, 20, 12, 0);
    let mut conn = db.pool.acquire().await.expect("connection");

    let hh_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "Семейный",
        FilterSpec {
            assignee: AssigneeFilter::User(household.member_id),
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("household view");
    let owner_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(household.owner_id),
        "Личный владельца",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("owner view");
    let member_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(household.member_id),
        "Личный участника",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("member view");

    // Удаление участника владельцем чистит только его личные виды.
    members::remove(
        &mut conn,
        household.household_id,
        &household.owner(),
        household.member_id,
        now,
    )
    .await
    .expect("remove member");

    assert!(matches!(
        saved_views::get_visible(
            &mut conn,
            household.household_id,
            member_view.id,
            Some(household.member_id),
        )
        .await,
        Err(DomainError::NotFound)
    ));
    assert!(
        saved_views::get_visible(&mut conn, household.household_id, hh_view.id, None)
            .await
            .is_ok()
    );
    assert!(
        saved_views::get_visible(
            &mut conn,
            household.household_id,
            owner_view.id,
            Some(household.owner_id),
        )
        .await
        .is_ok()
    );

    // Создание personal-вида для мягко удалённого участника возвращает Validation.
    let deleted_owner_err = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(household.member_id),
        "Для удалённого",
        FilterSpec::default(),
        now,
    )
    .await
    .expect_err("soft-deleted owner must return Validation");
    assert!(
        matches!(deleted_owner_err, DomainError::Validation(_)),
        "{deleted_owner_err:?}"
    );

    // Ссылка на удалённого участника в семейном виде отмечается как устаревшая.
    let stale =
        saved_views::describe_stale_refs(&mut conn, household.household_id, &hh_view.filter)
            .await
            .expect("describe stale refs");
    assert!(!stale.list_unavailable);
    assert!(stale.assignee_unavailable);

    // Самостоятельный выход участника (members::leave) тоже чистит его личные виды.
    let leaving = users::add(
        &mut conn,
        household.household_id,
        UserRole::Member,
        NewMember {
            telegram_user_id: 9_100_000_001,
            telegram_chat_id: 9_100_000_001,
            display_name: "Уходящий".into(),
            username: None,
        },
        &tasklerq::admin::admin_actor(),
        now,
    )
    .await
    .expect("add leaving member");
    let leaving_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(leaving.id),
        "Моё",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("leaving personal view");

    let leaving_actor = Actor::user(leaving.id, UserRole::Member);
    members::leave(&mut conn, household.household_id, &leaving_actor, now)
        .await
        .expect("member leave");

    assert!(matches!(
        saved_views::get_visible(
            &mut conn,
            household.household_id,
            leaving_view.id,
            Some(leaving.id),
        )
        .await,
        Err(DomainError::NotFound)
    ));
    assert!(
        saved_views::get_visible(&mut conn, household.household_id, hh_view.id, None)
            .await
            .is_ok()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_export_includes_saved_views_and_filters_deleted_owners() {
    use tasklerq::domain::search::{DuePreset, FilterSpec, SavedViewScope, SearchSort};
    use tasklerq::storage::repositories::saved_views;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let other_household = support::create_household(&db.pool).await;
    let now = support::utc(2026, 11, 20, 14, 0);
    let mut conn = db.pool.acquire().await.expect("connection");

    saved_views::create(
        &mut conn,
        other_household.household_id,
        SavedViewScope::Household,
        None,
        "Чужой вид",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("other household view");

    let hh_filter = FilterSpec {
        due: Some(DuePreset::Today),
        sort: SearchSort::DueAsc,
        ..FilterSpec::default()
    };
    let hh_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "На сегодня",
        hh_filter.clone(),
        now,
    )
    .await
    .expect("household view");
    let owner_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(household.owner_id),
        "Личный",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("owner view");
    let _orphan_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(household.member_id),
        "Сиротский",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("member view");

    // Имитация мягкого удаления участника во время отката на v0.3.2 (без очистки saved_views).
    sqlx::query("UPDATE users SET deleted_at = $2 WHERE id = $1")
        .bind(household.member_id)
        .bind(now)
        .execute(&mut *conn)
        .await
        .expect("soft-delete member");
    drop(conn);

    let exported = tasklerq::admin::export(
        &db.pool,
        TenancyMode::Multi,
        Some(household.household_id),
        now,
    )
    .await
    .expect("admin export");

    assert_eq!(exported.saved_views.len(), 2);
    assert_eq!(exported.saved_views[0].id, hh_view.id);
    assert_eq!(exported.saved_views[0].scope, SavedViewScope::Household);
    assert_eq!(exported.saved_views[0].owner_user_id, None);
    assert_eq!(exported.saved_views[0].name, "На сегодня");
    assert_eq!(exported.saved_views[0].filter, hh_filter);
    assert_eq!(exported.saved_views[0].created_at, now);
    assert_eq!(exported.saved_views[0].updated_at, now);

    assert_eq!(exported.saved_views[1].id, owner_view.id);
    assert_eq!(exported.saved_views[1].scope, SavedViewScope::Personal);
    assert_eq!(
        exported.saved_views[1].owner_user_id,
        Some(household.owner_id)
    );
    assert_eq!(exported.saved_views[1].name, "Личный");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_saved_view_creates_respect_the_limit() {
    use tasklerq::domain::search::{FilterSpec, SavedViewScope};
    use tasklerq::storage::repositories::saved_views;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = support::utc(2026, 11, 20, 15, 0);

    // Заполняем по 19 видов в каждой области (остаётся ровно 1 слот до лимита 20).
    let mut conn = db.pool.acquire().await.expect("connection");
    for idx in 0..(saved_views::MAX_SAVED_VIEWS_PER_SCOPE - 1) {
        saved_views::create(
            &mut conn,
            household.household_id,
            SavedViewScope::Household,
            None,
            &format!("Семейный {idx}"),
            FilterSpec::default(),
            now,
        )
        .await
        .expect("fill household views");
        saved_views::create(
            &mut conn,
            household.household_id,
            SavedViewScope::Personal,
            Some(household.owner_id),
            &format!("Личный {idx}"),
            FilterSpec::default(),
            now,
        )
        .await
        .expect("fill personal views");
    }
    drop(conn);

    for (scope, owner) in [
        (SavedViewScope::Household, None),
        (SavedViewScope::Personal, Some(household.owner_id)),
    ] {
        let mut handles = Vec::new();
        for idx in 0..8 {
            let pool = db.pool.clone();
            let household_id = household.household_id;
            handles.push(tokio::spawn(async move {
                let mut tx = pool.begin().await.expect("transaction");
                let result = saved_views::create(
                    &mut tx,
                    household_id,
                    scope,
                    owner,
                    &format!("Гонка {idx}"),
                    FilterSpec::default(),
                    now,
                )
                .await;
                match result {
                    Ok(view) => {
                        tx.commit().await.expect("commit");
                        Ok(view)
                    }
                    Err(error) => {
                        tx.rollback().await.expect("rollback");
                        Err(error)
                    }
                }
            }));
        }

        let mut created = 0;
        let mut conflicts = 0;
        for handle in handles {
            match handle.await.expect("join") {
                Ok(_) => created += 1,
                Err(DomainError::Conflict { .. }) => conflicts += 1,
                Err(other) => panic!("unexpected error for {scope:?}: {other:?}"),
            }
        }
        assert_eq!(
            created, 1,
            "only one create must fit the last slot ({scope:?})"
        );
        assert_eq!(conflicts, 7);
    }

    let mut conn = db.pool.acquire().await.expect("connection");
    let all = saved_views::list_for_user(&mut conn, household.household_id, household.owner_id)
        .await
        .expect("list for owner");
    assert_eq!(
        all.len(),
        usize::try_from(saved_views::MAX_SAVED_VIEWS_PER_SCOPE * 2).expect("usize")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_creation_seeds_eleven_default_shopping_categories() {
    use tasklerq::domain::shopping::DEFAULT_SHOPPING_CATEGORIES;
    use tasklerq::storage::repositories::shopping;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let categories = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("list categories");
    assert_eq!(categories.len(), DEFAULT_SHOPPING_CATEGORIES.len());
    let names: Vec<&str> = categories.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, DEFAULT_SHOPPING_CATEGORIES);
    let positions: Vec<i32> = categories.iter().map(|c| c.position).collect();
    assert_eq!(positions, (0..11).collect::<Vec<i32>>());

    // Повторный вызов seed_default_categories идемпотентен.
    shopping::seed_default_categories(&mut conn, household.household_id, Utc::now())
        .await
        .expect("idempotent seed_default_categories");
    let after = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("list after re-seed");
    assert_eq!(after.len(), 11);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_categories_crud_savepoint_and_limit() {
    use tasklerq::domain::shopping::MAX_SHOPPING_CATEGORIES;
    use tasklerq::storage::repositories::shopping;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let other = support::create_household(&db.pool).await;
    let now = Utc::now();

    let mut conn = db.pool.acquire().await.expect("connection");
    let created =
        shopping::create_category(&mut conn, household.household_id, "  Зоотовары  ", now)
            .await
            .expect("create category");
    assert_eq!(created.name, "Зоотовары");
    assert_eq!(created.position, 11);

    let fetched = shopping::get_category(&mut conn, household.household_id, created.id)
        .await
        .expect("get category");
    assert_eq!(fetched.id, created.id);
    assert!(matches!(
        shopping::get_category(&mut conn, other.household_id, created.id).await,
        Err(DomainError::NotFound)
    ));

    shopping::ensure_category(&mut conn, household.household_id, created.id)
        .await
        .expect("ensure own category");
    assert!(matches!(
        shopping::ensure_category(&mut conn, other.household_id, created.id).await,
        Err(DomainError::Validation(_))
    ));

    // Проверка SAVEPOINT внутри открытой транзакции: 23505 -> Conflict без 25P02.
    let mut tx = db.pool.begin().await.expect("tx");
    let dup_create =
        shopping::create_category(&mut tx, household.household_id, "зоотовары", now).await;
    assert!(
        matches!(dup_create, Err(DomainError::Conflict { .. })),
        "duplicate create must return Conflict, got {dup_create:?}"
    );
    let probe: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&mut *tx)
        .await
        .expect("transaction must remain usable after 23505 on create_category");
    assert_eq!(probe, 1);

    let dup_rename = shopping::rename_category(
        &mut tx,
        household.household_id,
        created.id,
        "аптека",
        now + Duration::seconds(5),
    )
    .await;
    assert!(
        matches!(dup_rename, Err(DomainError::Conflict { .. })),
        "duplicate rename must return Conflict, got {dup_rename:?}"
    );
    let probe2: i32 = sqlx::query_scalar("SELECT 2")
        .fetch_one(&mut *tx)
        .await
        .expect("transaction must remain usable after 23505 on rename_category");
    assert_eq!(probe2, 2);

    let renamed = shopping::rename_category(
        &mut tx,
        household.household_id,
        created.id,
        "Питомцы",
        now + Duration::seconds(10),
    )
    .await
    .expect("rename category");
    assert_eq!(renamed.name, "Питомцы");
    tx.commit().await.expect("commit");

    // Лимит 50 категорий (11 стартовых + 1 созданная + 38 = 50).
    for idx in 0..(MAX_SHOPPING_CATEGORIES - 12) {
        shopping::create_category(
            &mut conn,
            household.household_id,
            &format!("Отдел {idx}"),
            now,
        )
        .await
        .expect("create within limit");
    }
    let overflow =
        shopping::create_category(&mut conn, household.household_id, "Пятьдесят первый", now).await;
    assert!(
        matches!(overflow, Err(DomainError::Conflict { .. })),
        "51st category must return Conflict, got {overflow:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_category_delete_updates_items_without_version_increment() {
    use tasklerq::storage::repositories::shopping;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let t0 = Utc::now();
    let t1 = t0 + Duration::seconds(30);

    let mut conn = db.pool.acquire().await.expect("connection");
    let cat = shopping::create_category(&mut conn, household.household_id, "Зоотовары", t0)
        .await
        .expect("create category");

    let item = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &household.owner(),
        support::new_item(household.shopping_list_id, "Корм"),
    )
    .await;

    sqlx::query("UPDATE items SET category_id = $1, updated_at = $2 WHERE id = $3")
        .bind(cat.id)
        .bind(t0)
        .bind(item.id)
        .execute(&mut *conn)
        .await
        .expect("assign category");

    let version_before: i32 = sqlx::query_scalar("SELECT version FROM items WHERE id = $1")
        .bind(item.id)
        .fetch_one(&mut *conn)
        .await
        .expect("version before");

    shopping::delete_category(&mut conn, household.household_id, cat.id, t1)
        .await
        .expect("delete category");

    let (cat_after, version_after, updated_after): (Option<Uuid>, i32, DateTime<Utc>) =
        sqlx::query_as("SELECT category_id, version, updated_at FROM items WHERE id = $1")
            .bind(item.id)
            .fetch_one(&mut *conn)
            .await
            .expect("item after delete_category");
    assert_eq!(cat_after, None);
    assert_eq!(version_after, version_before);
    assert_eq!(updated_after.timestamp(), t1.timestamp());

    assert!(matches!(
        shopping::delete_category(&mut conn, household.household_id, cat.id, t1).await,
        Err(DomainError::NotFound)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_categories_reorder_requires_exact_full_set() {
    use tasklerq::storage::repositories::shopping;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let other = support::create_household(&db.pool).await;
    let now = Utc::now() + Duration::seconds(15);

    let mut conn = db.pool.acquire().await.expect("connection");
    let cats = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("list");
    let other_cats = shopping::list_categories(&mut conn, other.household_id)
        .await
        .expect("other list");

    // Неполный набор -> Validation.
    let partial: Vec<Uuid> = cats.iter().take(3).map(|c| c.id).collect();
    assert!(matches!(
        shopping::reorder_categories(&mut conn, household.household_id, &partial, now).await,
        Err(DomainError::Validation(_))
    ));

    // Дубликат -> Validation.
    let mut with_dup: Vec<Uuid> = cats.iter().map(|c| c.id).collect();
    with_dup[1] = with_dup[0];
    assert!(matches!(
        shopping::reorder_categories(&mut conn, household.household_id, &with_dup, now).await,
        Err(DomainError::Validation(_))
    ));

    // Чужой ID -> Validation.
    let mut with_foreign: Vec<Uuid> = cats.iter().map(|c| c.id).collect();
    with_foreign[0] = other_cats[0].id;
    assert!(matches!(
        shopping::reorder_categories(&mut conn, household.household_id, &with_foreign, now).await,
        Err(DomainError::Validation(_))
    ));

    // Полный обратный порядок -> успех.
    let reversed: Vec<Uuid> = cats.iter().rev().map(|c| c.id).collect();
    let reordered = shopping::reorder_categories(&mut conn, household.household_id, &reversed, now)
        .await
        .expect("reorder");
    let reordered_ids: Vec<Uuid> = reordered.iter().map(|c| c.id).collect();
    assert_eq!(reordered_ids, reversed);
    assert_eq!(reordered[0].position, 0);
    assert_eq!(reordered[10].position, 10);
    assert_eq!(reordered[0].updated_at.timestamp(), now.timestamp());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_stores_crud_savepoint_limit_order_and_move() {
    use tasklerq::domain::shopping::MAX_SHOPPING_STORES;
    use tasklerq::storage::repositories::shopping::{self, MoveDirection};

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let other = support::create_household(&db.pool).await;
    let now = Utc::now();

    let mut conn = db.pool.acquire().await.expect("connection");
    let cats = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("categories");
    let other_cats = shopping::list_categories(&mut conn, other.household_id)
        .await
        .expect("other categories");

    let store_a = shopping::create_store(&mut conn, household.household_id, "Пятёрочка", now)
        .await
        .expect("create store A");
    let store_b = shopping::create_store(&mut conn, household.household_id, "Лента", now)
        .await
        .expect("create store B");
    assert!(store_a.category_ids.is_empty());

    // SAVEPOINT внутри открытой транзакции: дубликат имени магазина не вызывает 25P02.
    let mut tx = db.pool.begin().await.expect("tx");
    let dup_store = shopping::create_store(&mut tx, household.household_id, "пятёрочка", now).await;
    assert!(matches!(dup_store, Err(DomainError::Conflict { .. })));
    let probe: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&mut *tx)
        .await
        .expect("tx usable after create_store 23505");
    assert_eq!(probe, 1);

    let dup_rename = shopping::rename_store(
        &mut tx,
        household.household_id,
        store_b.id,
        "ПЯТЁРОЧКА",
        now,
    )
    .await;
    assert!(matches!(dup_rename, Err(DomainError::Conflict { .. })));
    let probe2: i32 = sqlx::query_scalar("SELECT 2")
        .fetch_one(&mut *tx)
        .await
        .expect("tx usable after rename_store 23505");
    assert_eq!(probe2, 2);
    tx.commit().await.expect("commit");

    // set_store_order: дубликат и чужой ID -> Validation.
    assert!(matches!(
        shopping::set_store_order(
            &mut conn,
            household.household_id,
            store_a.id,
            &[cats[0].id, cats[0].id],
            now,
        )
        .await,
        Err(DomainError::Validation(_))
    ));
    assert!(matches!(
        shopping::set_store_order(
            &mut conn,
            household.household_id,
            store_a.id,
            &[other_cats[0].id],
            now,
        )
        .await,
        Err(DomainError::Validation(_))
    ));

    // Частичный порядок [cats[3], cats[1]], затем move_category_in_store Down на cats[1]
    // должен материализовать полный эффективный порядок и поменять cats[1] с первым ненастроенным (cats[0]).
    let partial_order = vec![cats[3].id, cats[1].id];
    let updated = shopping::set_store_order(
        &mut conn,
        household.household_id,
        store_a.id,
        &partial_order,
        now + Duration::seconds(5),
    )
    .await
    .expect("set partial order");
    assert_eq!(updated.category_ids, partial_order);

    let renamed = shopping::rename_store(
        &mut conn,
        household.household_id,
        store_a.id,
        "Перекрёсток",
        now + Duration::seconds(6),
    )
    .await
    .expect("rename store");
    assert_eq!(renamed.name, "Перекрёсток");
    assert_eq!(renamed.category_ids, partial_order);

    let moved = shopping::move_category_in_store(
        &mut conn,
        household.household_id,
        store_a.id,
        cats[1].id,
        MoveDirection::Down,
        now + Duration::seconds(10),
    )
    .await
    .expect("move down last configured category");
    assert_eq!(moved.category_ids.len(), cats.len());
    assert_eq!(moved.category_ids[0], cats[3].id);
    assert_eq!(moved.category_ids[1], cats[0].id);
    assert_eq!(moved.category_ids[2], cats[1].id);
    assert_eq!(moved.category_ids[3], cats[2].id);

    // Сдвиг на краях без паники.
    let at_top = shopping::move_category_in_store(
        &mut conn,
        household.household_id,
        store_a.id,
        cats[3].id,
        MoveDirection::Up,
        now + Duration::seconds(11),
    )
    .await
    .expect("move up at index 0");
    assert_eq!(at_top.category_ids, moved.category_ids);

    // Сброс порядка через [].
    let cleared = shopping::set_store_order(
        &mut conn,
        household.household_id,
        store_a.id,
        &[],
        now + Duration::seconds(12),
    )
    .await
    .expect("clear order");
    assert!(cleared.category_ids.is_empty());

    // Удаление магазина и NotFound.
    shopping::delete_store(&mut conn, household.household_id, store_b.id)
        .await
        .expect("delete store B");
    assert!(matches!(
        shopping::get_store(&mut conn, household.household_id, store_b.id).await,
        Err(DomainError::NotFound)
    ));

    // Лимит 20 магазинов (1 уже есть + 19 = 20).
    for idx in 0..(MAX_SHOPPING_STORES - 1) {
        shopping::create_store(
            &mut conn,
            household.household_id,
            &format!("Магазин {idx}"),
            now,
        )
        .await
        .expect("store within limit");
    }
    let overflow =
        shopping::create_store(&mut conn, household.household_id, "Двадцать первый", now).await;
    assert!(
        matches!(overflow, Err(DomainError::Conflict { .. })),
        "21st store must return Conflict, got {overflow:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_category_memory_skip_unnormalizable_and_evict_over_limit() {
    use tasklerq::domain::shopping::MAX_CATEGORY_MEMORY;
    use tasklerq::storage::repositories::shopping;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    let mut conn = db.pool.acquire().await.expect("connection");
    let cats = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("categories");
    let cat0 = cats[0].id;
    let cat1 = cats[1].id;

    // Ненормализуемые строки ("..." и 200x'İ') пропускаются без ошибки и без записи в БД.
    let expanded = "İ".repeat(200);
    for raw in ["...", expanded.as_str()] {
        shopping::remember_category(&mut conn, household.household_id, raw, cat0, now)
            .await
            .expect("remember unnormalizable is no-op");
        assert_eq!(
            shopping::lookup_memory(&mut conn, household.household_id, raw)
                .await
                .expect("lookup unnormalizable"),
            None
        );
        shopping::forget_memory(&mut conn, household.household_id, raw)
            .await
            .expect("forget unnormalizable is no-op");
    }
    let count_after_noop: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shopping_category_memory WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_one(&mut *conn)
            .await
            .expect("count");
    assert_eq!(count_after_noop, 0);

    // Обычный цикл remember / lookup / overwrite / forget.
    shopping::remember_category(&mut conn, household.household_id, "  Сырники! ", cat0, now)
        .await
        .expect("remember");
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "сырники")
            .await
            .expect("lookup"),
        Some(cat0)
    );
    shopping::remember_category(
        &mut conn,
        household.household_id,
        "сырники",
        cat1,
        now + Duration::seconds(1),
    )
    .await
    .expect("overwrite");
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "СЫРНИКИ")
            .await
            .expect("lookup overwritten"),
        Some(cat1)
    );
    shopping::forget_memory(&mut conn, household.household_id, "Сырники")
        .await
        .expect("forget");
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "сырники")
            .await
            .expect("lookup after forget"),
        None
    );

    // Вытеснение сверх 2000 самых старых по (updated_at ASC, normalized_title ASC).
    let base_time = now - Duration::hours(2);
    let mut titles = Vec::with_capacity(MAX_CATEGORY_MEMORY);
    let mut times = Vec::with_capacity(MAX_CATEGORY_MEMORY);
    for idx in 0..MAX_CATEGORY_MEMORY {
        titles.push(format!("item-{idx:04}"));
        // Первые две записи имеют одинаковый самый ранний updated_at:
        // item-0000 должна быть вытеснена раньше item-0001 по normalized_title ASC.
        let ts = if idx < 2 {
            base_time
        } else {
            base_time + Duration::seconds(i64::try_from(idx).expect("idx"))
        };
        times.push(ts);
    }
    sqlx::query(
        "INSERT INTO shopping_category_memory (household_id, normalized_title, category_id, updated_at)
         SELECT $1, title, $2, ts
         FROM UNNEST($3::text[], $4::timestamptz[]) AS t(title, ts)",
    )
    .bind(household.household_id)
    .bind(cat0)
    .bind(&titles)
    .bind(&times)
    .execute(&mut *conn)
    .await
    .expect("bulk insert 2000 memory rows");

    shopping::remember_category(
        &mut conn,
        household.household_id,
        "свежий товар",
        cat1,
        now + Duration::seconds(10),
    )
    .await
    .expect("remember 2001st");

    let count_after_evict: i64 =
        sqlx::query_scalar("SELECT count(*) FROM shopping_category_memory WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_one(&mut *conn)
            .await
            .expect("count after evict");
    assert_eq!(
        count_after_evict,
        i64::try_from(MAX_CATEGORY_MEMORY).expect("i64")
    );
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "item-0000")
            .await
            .expect("evicted oldest"),
        None,
        "item-0000 must be evicted first by (updated_at ASC, normalized_title ASC)"
    );
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "item-0001")
            .await
            .expect("second oldest kept"),
        Some(cat0)
    );
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "свежий товар")
            .await
            .expect("new item kept"),
        Some(cat1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn users_set_shopping_mode_preserves_notifications_and_returns_updated_user() {
    use serde_json::json;
    use tasklerq::domain::settings::{
        NOTIFICATIONS_KEY, NotificationSettings, NotificationSettingsUpdate, ProfileUpdate,
    };
    use tasklerq::domain::shopping::{ShoppingSortMode, ShoppingUserSettings};

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");

    // Сохраняем пользовательские настройки уведомлений до изменения shopping-режима.
    let updated_profile = users::update_profile(
        &mut conn,
        household.household_id,
        &household.owner(),
        ProfileUpdate {
            display_name: None,
            timezone: None,
            notifications: Some(NotificationSettingsUpdate {
                digest_enabled: Some(false),
                ..Default::default()
            }),
        },
        now,
    )
    .await
    .expect("update profile notifications");
    let before_notifications = updated_profile.settings[NOTIFICATIONS_KEY].clone();
    assert!(!NotificationSettings::from_settings(&updated_profile.settings).digest_enabled);

    let store_id = Uuid::now_v7();
    let user_after_store = users::set_shopping_mode(
        &mut conn,
        household.household_id,
        household.owner_id,
        household.shopping_list_id,
        ShoppingSortMode::Store(store_id),
        now + Duration::seconds(5),
    )
    .await
    .expect("set store mode");

    assert_eq!(
        user_after_store.settings[NOTIFICATIONS_KEY], before_notifications,
        "notifications settings must be preserved"
    );
    assert_eq!(
        ShoppingUserSettings::from_user_settings(&user_after_store.settings)
            .mode_for(household.shopping_list_id),
        ShoppingSortMode::Store(store_id)
    );

    // Повторное обновление на другой режим и нормализация не-объектного settings.
    sqlx::query("UPDATE users SET settings = $1 WHERE id = $2")
        .bind(json!("broken"))
        .bind(household.member_id)
        .execute(&mut *conn)
        .await
        .expect("corrupt settings");

    let member_after = users::set_shopping_mode(
        &mut conn,
        household.household_id,
        household.member_id,
        household.shopping_list_id,
        ShoppingSortMode::Default,
        now + Duration::seconds(10),
    )
    .await
    .expect("normalize non-object settings");
    assert!(member_after.settings.is_object());
    assert_eq!(
        ShoppingUserSettings::from_user_settings(&member_after.settings)
            .mode_for(household.shopping_list_id),
        ShoppingSortMode::Default
    );

    // Чужой household -> NotFound.
    let other = support::create_household(&db.pool).await;
    assert!(matches!(
        users::set_shopping_mode(
            &mut conn,
            other.household_id,
            household.owner_id,
            household.shopping_list_id,
            ShoppingSortMode::Category,
            now,
        )
        .await,
        Err(DomainError::NotFound)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_items_create_and_update_autocategorization_and_memory() {
    use tasklerq::domain::models::ItemPatch;
    use tasklerq::domain::validation::validate_new_item;
    use tasklerq::storage::repositories::shopping;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let actor = household.owner();
    let now = Utc::now();
    let today = now.date_naive();
    let mut conn = db.pool.acquire().await.expect("connection");

    let cats = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("categories");
    let cat_a = cats[0].id;
    let cat_b = cats[1].id;
    let foreign_cat = shopping::list_categories(&mut conn, foreign.household_id)
        .await
        .expect("foreign categories")[0]
        .id;

    // 1. Создание с Field::Value обучает память household.
    let mut syrniki = support::new_item(household.shopping_list_id, "Сырники");
    syrniki.category_id = Field::Value(cat_a);
    let created_syrniki = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        syrniki,
    )
    .await;
    assert_eq!(created_syrniki.category_id, Some(cat_a));
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "сырники")
            .await
            .expect("lookup"),
        Some(cat_a)
    );

    // 2. Создание с Field::Missing подставляет категорию из памяти; незнакомый товар -> None.
    let mut syrniki_auto = support::new_item(household.shopping_list_id, "  сырники! ");
    syrniki_auto.category_id = Field::Missing;
    let auto_item = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        syrniki_auto,
    )
    .await;
    assert_eq!(auto_item.category_id, Some(cat_a));

    let unknown_item = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        support::new_item(household.shopping_list_id, "Незнакомый товар"),
    )
    .await;
    assert_eq!(unknown_item.category_id, None);

    // 3. Создание с Field::Null отключает автокатегоризацию и не меняет память.
    let mut syrniki_null = support::new_item(household.shopping_list_id, "Сырники");
    syrniki_null.category_id = Field::Null;
    let null_item = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        syrniki_null,
    )
    .await;
    assert_eq!(null_item.category_id, None);
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "сырники")
            .await
            .expect("memory intact"),
        Some(cat_a)
    );

    // 4. Чужая категория при создании -> Validation (422).
    let mut with_foreign = support::new_item(household.shopping_list_id, "Кефир");
    with_foreign.category_id = Field::Value(foreign_cat);
    let validated = validate_new_item(ListKind::Shopping, "Europe/Moscow", with_foreign, today)
        .expect("domain validation passes");
    let foreign_err = items::create(
        &mut conn,
        household.household_id,
        &actor,
        household.shopping_list_id,
        validated,
        None,
        now,
    )
    .await
    .expect_err("foreign category must be rejected");
    assert!(matches!(foreign_err, DomainError::Validation(_)));

    // 5. items::update: Field::Missing при правке опечатки сохраняет категорию.
    let typo_fixed = items::update(
        &mut conn,
        household.household_id,
        &actor,
        auto_item.id,
        auto_item.version,
        ItemPatch {
            title: Some("Сырники домашние".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(1),
    )
    .await
    .expect("typo fix");
    assert_eq!(typo_fixed.category_id, Some(cat_a));

    // 6. items::update: отказ 409 (устаревшая версия) и 422 (чужая категория) не меняют память.
    let stale_err = items::update(
        &mut conn,
        household.household_id,
        &actor,
        created_syrniki.id,
        created_syrniki.version + 99,
        ItemPatch {
            category_id: Field::Value(cat_b),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(2),
    )
    .await
    .expect_err("stale version");
    assert!(matches!(stale_err, DomainError::Conflict { .. }));
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "сырники")
            .await
            .expect("memory after 409"),
        Some(cat_a)
    );

    let invalid_cat_err = items::update(
        &mut conn,
        household.household_id,
        &actor,
        created_syrniki.id,
        created_syrniki.version,
        ItemPatch {
            category_id: Field::Value(foreign_cat),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(3),
    )
    .await
    .expect_err("foreign category on update");
    assert!(matches!(invalid_cat_err, DomainError::Validation(_)));
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "сырники")
            .await
            .expect("memory after 422"),
        Some(cat_a)
    );

    // 7. items::update: повторная передача того же cat_a (unchanged) обновляет updated_at памяти,
    // но НЕ инкрементирует items.version.
    let mem_time_before: DateTime<Utc> = sqlx::query_scalar(
        "SELECT updated_at FROM shopping_category_memory
         WHERE household_id = $1 AND normalized_title = 'сырники'",
    )
    .bind(household.household_id)
    .fetch_one(&mut *conn)
    .await
    .expect("memory timestamp before");

    let bump_at = mem_time_before + Duration::seconds(30);
    let same_cat = items::update(
        &mut conn,
        household.household_id,
        &actor,
        created_syrniki.id,
        created_syrniki.version,
        ItemPatch {
            category_id: Field::Value(cat_a),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        bump_at,
    )
    .await
    .expect("same category update");
    assert_eq!(
        same_cat.version, created_syrniki.version,
        "unchanged item must not increment version"
    );
    let mem_time_after: DateTime<Utc> = sqlx::query_scalar(
        "SELECT updated_at FROM shopping_category_memory
         WHERE household_id = $1 AND normalized_title = 'сырники'",
    )
    .bind(household.household_id)
    .fetch_one(&mut *conn)
    .await
    .expect("memory timestamp after");
    assert!(
        mem_time_after > mem_time_before,
        "memory updated_at must advance even when item is unchanged"
    );

    // 8. items::update: Field::Null на позиции, у которой category_id уже None,
    // удаляет правило памяти и не инкрементирует version.
    let cleared_noop = items::update(
        &mut conn,
        household.household_id,
        &actor,
        null_item.id,
        null_item.version,
        ItemPatch {
            category_id: Field::Null,
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        bump_at + Duration::seconds(5),
    )
    .await
    .expect("null patch on already-null item");
    assert_eq!(cleared_noop.version, null_item.version);
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "сырники")
            .await
            .expect("memory forgotten"),
        None
    );

    // 9. items::update на не-Shopping списке отклоняет Field::Value(cat_a) с Validation (422).
    let task_item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        support::new_item(household.tasks_list_id, "Обычная задача"),
    )
    .await;
    let non_shopping_err = items::update(
        &mut conn,
        household.household_id,
        &actor,
        task_item.id,
        task_item.version,
        ItemPatch {
            category_id: Field::Value(cat_a),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        bump_at + Duration::seconds(10),
    )
    .await
    .expect_err("non-shopping update with category_id must fail");
    assert!(matches!(non_shopping_err, DomainError::Validation(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_by_list_sorted_orders_default_category_and_store_with_flat_done() {
    use tasklerq::domain::shopping::ShoppingSortMode;
    use tasklerq::storage::repositories::shopping;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");

    let cats = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("categories");
    // cats[0] ("Овощи и фрукты"), cats[1] ("Молочное и яйца"), cats[3] ("Хлеб и выпечка").
    let cat_veg = cats[0].id;
    let cat_dairy = cats[1].id;
    let cat_bread = cats[3].id;

    let store = shopping::create_store(&mut conn, household.household_id, "Пятёрочка", now)
        .await
        .expect("create store");
    // В магазине настроен порядок [Хлеб, Молочное]; Овощи — ненастроенный отдел.
    shopping::set_store_order(
        &mut conn,
        household.household_id,
        store.id,
        &[cat_bread, cat_dairy],
        now,
    )
    .await
    .expect("set store order");

    // Создаём открытые позиции в порядке: Губки (None), Хлеб (cat_bread), Яблоки (cat_veg), Молоко (cat_dairy).
    let mut sponges = support::new_item(household.shopping_list_id, "Губки");
    sponges.category_id = Field::Null;
    let _sponges = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        sponges,
    )
    .await;

    let mut bread = support::new_item(household.shopping_list_id, "Хлеб");
    bread.category_id = Field::Value(cat_bread);
    let _bread = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        bread,
    )
    .await;

    let mut apples = support::new_item(household.shopping_list_id, "Яблоки");
    apples.category_id = Field::Value(cat_veg);
    let _apples = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        apples,
    )
    .await;

    let mut milk = support::new_item(household.shopping_list_id, "Молоко");
    milk.category_id = Field::Value(cat_dairy);
    let _milk = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        milk,
    )
    .await;

    // Выполненные позиции с разбросанными категориями: внизу всегда плоским списком по position!
    let mut done_bread = support::new_item(household.shopping_list_id, "Батон (куплен)");
    done_bread.category_id = Field::Value(cat_bread);
    let done_bread = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        done_bread,
    )
    .await;
    items::complete(
        &mut conn,
        household.household_id,
        &actor,
        done_bread.id,
        Some(done_bread.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete done_bread");

    let mut done_veg = support::new_item(household.shopping_list_id, "Морковь (куплена)");
    done_veg.category_id = Field::Value(cat_veg);
    let done_veg = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        done_veg,
    )
    .await;
    items::complete(
        &mut conn,
        household.household_id,
        &actor,
        done_veg.id,
        Some(done_veg.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete done_veg");

    let titles = |list: Vec<tasklerq::domain::models::Item>| -> Vec<String> {
        list.into_iter().map(|item| item.title).collect()
    };

    // Default: по position (открытые сверху, выполненные внизу).
    let by_default = items::list_by_list_sorted(
        &mut conn,
        household.household_id,
        household.shopping_list_id,
        ShoppingSortMode::Default,
    )
    .await
    .expect("default sort");
    assert_eq!(
        titles(by_default),
        vec![
            "Губки",
            "Хлеб",
            "Яблоки",
            "Молоко",
            "Батон (куплен)",
            "Морковь (куплена)",
        ]
    );

    // Category: Овощи (0), Молочное (1), Хлеб (3), Без категории; выполненные плоским списком.
    let by_category = items::list_by_list_sorted(
        &mut conn,
        household.household_id,
        household.shopping_list_id,
        ShoppingSortMode::Category,
    )
    .await
    .expect("category sort");
    assert_eq!(
        titles(by_category),
        vec![
            "Яблоки",
            "Молоко",
            "Хлеб",
            "Губки",
            "Батон (куплен)",
            "Морковь (куплена)",
        ]
    );

    // Store: Хлеб (sc=0), Молочное (sc=1), Овощи (ненастроенный, c=0), Без категории; выполненные плоским списком.
    let by_store = items::list_by_list_sorted(
        &mut conn,
        household.household_id,
        household.shopping_list_id,
        ShoppingSortMode::Store(store.id),
    )
    .await
    .expect("store sort");
    assert_eq!(
        titles(by_store),
        vec![
            "Хлеб",
            "Молоко",
            "Яблоки",
            "Губки",
            "Батон (куплен)",
            "Морковь (куплена)",
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item_reminders_create_read_and_partial_update() {
    use tasklerq::domain::models::{ItemPatch, ItemReminderMode};

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let now = Utc
        .with_ymd_and_hms(2026, 11, 10, 9, 0, 0)
        .single()
        .expect("now");
    let remind_t1 = now + Duration::hours(2);
    let remind_t2 = now + Duration::hours(4);

    // 1. create с Custom (несортированные смещения) и remind_at → сохраняется по убыванию.
    let mut input = support::new_item(household.tasks_list_id, "Оплатить счета");
    input.reminder_mode = Some(ItemReminderMode::Custom);
    input.reminder_offsets = Some(vec![15, 1440]);
    input.remind_at = Some(remind_t1);
    let created =
        support::create_item(&db.pool, &household, household.tasks_list_id, &actor, input).await;
    assert_eq!(created.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(created.reminder_offsets, Some(vec![1440, 15]));
    assert_eq!(created.remind_at, Some(remind_t1));

    let mut conn = db.pool.acquire().await.expect("connection");
    let loaded = items::get(&mut conn, household.household_id, created.id)
        .await
        .expect("get created");
    assert_eq!(loaded.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(loaded.reminder_offsets, Some(vec![1440, 15]));
    assert_eq!(loaded.remind_at, Some(remind_t1));

    // 2. Повторный PATCH с теми же значениями (даже несортированными offsets) → unchanged (версия не растёт).
    let same = items::update(
        &mut conn,
        household.household_id,
        &actor,
        loaded.id,
        loaded.version,
        ItemPatch {
            reminder_mode: Field::Value(ItemReminderMode::Custom),
            reminder_offsets: Field::Value(vec![15, 1440]),
            remind_at: Field::Value(remind_t1),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect("unchanged patch");
    assert_eq!(same.version, loaded.version);

    // 3. Field::Null на reminder_mode + конфликтующий reminder_offsets = Value → 422.
    let err = items::update(
        &mut conn,
        household.household_id,
        &actor,
        loaded.id,
        loaded.version,
        ItemPatch {
            reminder_mode: Field::Null,
            reminder_offsets: Field::Value(vec![30]),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("null mode + value offsets must fail");
    assert!(matches!(err, DomainError::Validation(_)));

    // 4. Field::Null на reminder_mode с Missing offsets → сброс в Default, автоочистка offsets, сохранение remind_at.
    let reset_default = items::update(
        &mut conn,
        household.household_id,
        &actor,
        loaded.id,
        loaded.version,
        ItemPatch {
            reminder_mode: Field::Null,
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect("reset to default");
    assert_eq!(reset_default.version, loaded.version + 1);
    assert_eq!(reset_default.reminder_mode, ItemReminderMode::Default);
    assert_eq!(reset_default.reminder_offsets, None);
    assert_eq!(reset_default.remind_at, Some(remind_t1));

    // 5. Default → Custom с валидными смещениями.
    let custom_again = items::update(
        &mut conn,
        household.household_id,
        &actor,
        reset_default.id,
        reset_default.version,
        ItemPatch {
            reminder_mode: Field::Value(ItemReminderMode::Custom),
            reminder_offsets: Field::Value(vec![30, 60]),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect("back to custom");
    assert_eq!(custom_again.reminder_mode, ItemReminderMode::Custom);
    assert_eq!(custom_again.reminder_offsets, Some(vec![60, 30]));
    assert_eq!(custom_again.remind_at, Some(remind_t1));

    // 6. Custom → Mute с конфликтующим remind_at = Value → 422.
    let err = items::update(
        &mut conn,
        household.household_id,
        &actor,
        custom_again.id,
        custom_again.version,
        ItemPatch {
            reminder_mode: Field::Value(ItemReminderMode::Mute),
            remind_at: Field::Value(remind_t2),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("mute + remind_at must fail");
    assert!(matches!(err, DomainError::Validation(_)));

    // 7. Custom → Mute с Missing offsets и remind_at → автоочистка обоих.
    let muted = items::update(
        &mut conn,
        household.household_id,
        &actor,
        custom_again.id,
        custom_again.version,
        ItemPatch {
            reminder_mode: Field::Value(ItemReminderMode::Mute),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect("mute with auto-clear");
    assert_eq!(muted.reminder_mode, ItemReminderMode::Mute);
    assert_eq!(muted.reminder_offsets, None);
    assert_eq!(muted.remind_at, None);

    // 8. Уже Mute: PATCH с reminder_mode = Missing и remind_at = Value (или offsets = Value) → 422.
    let err = items::update(
        &mut conn,
        household.household_id,
        &actor,
        muted.id,
        muted.version,
        ItemPatch {
            remind_at: Field::Value(remind_t2),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("already muted + remind_at must fail");
    assert!(matches!(err, DomainError::Validation(_)));

    let err = items::update(
        &mut conn,
        household.household_id,
        &actor,
        muted.id,
        muted.version,
        ItemPatch {
            reminder_offsets: Field::Value(vec![15]),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("already muted + offsets must fail");
    assert!(matches!(err, DomainError::Validation(_)));

    // 9. Shopping и Checklist отклоняют поля напоминаний в update → 422.
    let shop_item = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        support::new_item(household.shopping_list_id, "Молоко"),
    )
    .await;
    let err = items::update(
        &mut conn,
        household.household_id,
        &actor,
        shop_item.id,
        shop_item.version,
        ItemPatch {
            reminder_mode: Field::Value(ItemReminderMode::Mute),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("shopping mute must fail");
    assert!(matches!(err, DomainError::Validation(_)));

    let checklist = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Checklist,
        "Чек-лист",
        now,
    )
    .await
    .expect("checklist");
    let check_item = support::create_item(
        &db.pool,
        &household,
        checklist.id,
        &actor,
        support::new_item(checklist.id, "Паспорт"),
    )
    .await;
    let err = items::update(
        &mut conn,
        household.household_id,
        &actor,
        check_item.id,
        check_item.version,
        ItemPatch {
            remind_at: Field::Value(remind_t2),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect_err("checklist remind_at must fail");
    assert!(matches!(err, DomainError::Validation(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_for_digest_view_filters_and_has_no_limit_20() {
    use tasklerq::domain::search::{FilterSpec, StatusQuery};

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let now = Utc
        .with_ymd_and_hms(2026, 11, 10, 10, 0, 0)
        .single()
        .expect("now");

    // 25 открытых задач (больше LIMIT 20).
    for idx in 1..=25 {
        let mut input = support::new_item(household.tasks_list_id, &format!("Задача {idx:02}"));
        input.due_at = Some(now + Duration::hours(idx));
        support::create_item(&db.pool, &household, household.tasks_list_id, &actor, input).await;
    }

    // 1 выполненная задача (не должна попасть, даже при StatusQuery::All).
    let done_task = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        support::new_item(household.tasks_list_id, "Выполненная"),
    )
    .await;
    let mut conn = db.pool.acquire().await.expect("connection");
    items::complete(
        &mut conn,
        household.household_id,
        &actor,
        done_task.id,
        Some(done_task.version),
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");

    // 1 покупка (не должна попасть).
    support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        support::new_item(household.shopping_list_id, "Хлеб"),
    )
    .await;

    // 1 прошедшее событие (не должно попасть при due = None).
    let mut past_ev = support::new_item(household.events_list_id, "Вчерашнее событие");
    past_ev.due_at = Some(now - Duration::hours(3));
    past_ev.end_at = Some(now - Duration::hours(2));
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &actor,
        past_ev,
    )
    .await;

    // 1 будущее событие (должно попасть).
    let mut future_ev = support::new_item(household.events_list_id, "Будущее событие");
    future_ev.due_at = Some(now + Duration::hours(30));
    future_ev.end_at = Some(now + Duration::hours(31));
    let future_ev = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &actor,
        future_ev,
    )
    .await;

    let spec = FilterSpec {
        status: StatusQuery::All,
        ..FilterSpec::default()
    };
    let hits = items::list_for_digest_view(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &spec,
        Some(household.owner_id),
    )
    .await
    .expect("list_for_digest_view");
    assert_eq!(
        hits.len(),
        26,
        "25 open tasks + 1 future event, no LIMIT 20"
    );
    assert!(hits.iter().all(|h| h.item.status == ItemStatus::Open));
    assert!(
        hits.iter()
            .any(|h| h.item.id == future_ev.id && h.list_kind == ListKind::Events)
    );
    assert!(hits.iter().all(|h| h.item.title != "Вчерашнее событие"));
    assert!(hits.iter().all(|h| h.item.title != "Хлеб"));

    // Сортировка SearchSort::PriorityDesc и текстовый фильтр spec.q.
    let mut high_alpha = support::new_item(household.tasks_list_id, "Сводка альфа срочно");
    high_alpha.priority = ItemPriority::Urgent;
    high_alpha.due_at = Some(now + Duration::hours(50));
    let high_alpha = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        high_alpha,
    )
    .await;

    let mut low_alpha = support::new_item(household.tasks_list_id, "Сводка альфа низкий");
    low_alpha.priority = ItemPriority::Low;
    low_alpha.due_at = Some(now + Duration::hours(1));
    let low_alpha = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &actor,
        low_alpha,
    )
    .await;

    let q_spec = FilterSpec {
        q: Some("альфа".to_owned()),
        sort: tasklerq::domain::search::SearchSort::PriorityDesc,
        ..FilterSpec::default()
    };
    let q_hits = items::list_for_digest_view(
        &mut conn,
        household.household_id,
        "Europe/Moscow",
        "Europe/Moscow",
        now,
        &q_spec,
        Some(household.owner_id),
    )
    .await
    .expect("list_for_digest_view with q and PriorityDesc");
    let q_ids: Vec<Uuid> = q_hits.iter().map(|h| h.item.id).collect();
    assert_eq!(
        q_ids,
        vec![high_alpha.id, low_alpha.id],
        "PriorityDesc + q must return only matching tasks ordered by priority"
    );

    // Несовместимые FilterSpec отклоняются.
    let checklist = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Checklist,
        "Чек-лист",
        now,
    )
    .await
    .expect("checklist");

    for bad_spec in [
        FilterSpec {
            status: StatusQuery::Done,
            ..FilterSpec::default()
        },
        FilterSpec {
            list_kind: Some(ListKind::Shopping),
            ..FilterSpec::default()
        },
        FilterSpec {
            list_kind: Some(ListKind::Checklist),
            ..FilterSpec::default()
        },
        FilterSpec {
            list_id: Some(household.shopping_list_id),
            ..FilterSpec::default()
        },
        FilterSpec {
            list_id: Some(checklist.id),
            ..FilterSpec::default()
        },
    ] {
        let err = items::list_for_digest_view(
            &mut conn,
            household.household_id,
            "Europe/Moscow",
            "Europe/Moscow",
            now,
            &bad_spec,
            Some(household.owner_id),
        )
        .await
        .expect_err("incompatible view must be rejected");
        assert!(matches!(err, DomainError::Validation(_)));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_member_notifications_preserves_other_settings_and_syncs_lead() {
    use tasklerq::domain::settings::{NotificationSettings, NotificationSettingsUpdate};
    use tasklerq::domain::shopping::{ShoppingSortMode, ShoppingUserSettings};

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc
        .with_ymd_and_hms(2026, 11, 10, 10, 0, 0)
        .single()
        .expect("now");

    let mut conn = db.pool.acquire().await.expect("connection");
    users::set_shopping_mode(
        &mut conn,
        household.household_id,
        household.member_id,
        household.shopping_list_id,
        ShoppingSortMode::Category,
        now,
    )
    .await
    .expect("set shopping mode");

    let update = NotificationSettingsUpdate {
        task_reminder_offsets: Some(vec![2880, 10_080]),
        urgent_bypass_quiet_hours: Some(true),
        digest_skip_empty: Some(true),
        ..NotificationSettingsUpdate::default()
    };
    let (before, after) = users::update_member_notifications(
        &mut conn,
        household.household_id,
        household.member_id,
        update,
        now + Duration::minutes(5),
    )
    .await
    .expect("update_member_notifications");

    let before_ns = NotificationSettings::from_settings(&before.settings);
    let after_ns = NotificationSettings::from_settings(&after.settings);
    assert!(!before_ns.urgent_bypass_quiet_hours);
    assert!(after_ns.urgent_bypass_quiet_hours);
    assert!(after_ns.digest_skip_empty);
    assert_eq!(after_ns.task_reminder_offsets, vec![10_080, 2880]);
    assert_eq!(
        after_ns.lead_minutes, 1440,
        "legacy lead_minutes clamped into 5..=1440"
    );

    // Другие ключи users.settings (shopping) сохранены.
    let shopping = ShoppingUserSettings::from_user_settings(&after.settings);
    assert_eq!(
        shopping.mode_for(household.shopping_list_id),
        ShoppingSortMode::Category
    );

    // Чужой household → NotFound.
    let other_household = support::create_household(&db.pool).await;
    let err = users::update_member_notifications(
        &mut conn,
        other_household.household_id,
        household.member_id,
        NotificationSettingsUpdate::default(),
        now,
    )
    .await
    .expect_err("foreign member must be NotFound");
    assert!(matches!(err, DomainError::NotFound));

    // Мягко удалённый участник → NotFound.
    sqlx::query("UPDATE users SET deleted_at = $2 WHERE id = $1")
        .bind(household.member_id)
        .bind(now)
        .execute(&mut *conn)
        .await
        .expect("soft delete member");
    let err = users::update_member_notifications(
        &mut conn,
        household.household_id,
        household.member_id,
        NotificationSettingsUpdate::default(),
        now,
    )
    .await
    .expect_err("deleted member must be NotFound");
    assert!(matches!(err, DomainError::NotFound));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notifications_digest_view_id_roundtrip() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc
        .with_ymd_and_hms(2026, 11, 10, 8, 30, 0)
        .single()
        .expect("now");
    let view_id = Uuid::now_v7();

    let mut conn = db.pool.acquire().await.expect("connection");
    let delivery = notifications::NewDelivery {
        household_id: household.household_id,
        user_id: household.owner_id,
        item_id: None,
        kind: notifications::NotificationKind::Digest,
        occurrence_key: "digest:2026-11-10",
        origin_key: None,
        replaces_message_id: None,
        scheduled_at: now,
    };
    let inserted = notifications::insert_digest(&mut conn, &delivery, Some(view_id), now)
        .await
        .expect("insert_digest");
    assert_eq!(inserted, 1);

    let delivery_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM notification_deliveries
         WHERE user_id = $1 AND kind = 'digest' AND occurrence_key = 'digest:2026-11-10'",
    )
    .bind(household.owner_id)
    .fetch_one(&mut *conn)
    .await
    .expect("delivery id");

    assert_eq!(
        notifications::get_digest_view_id(&mut conn, delivery_id)
            .await
            .expect("get_digest_view_id"),
        Some(view_id)
    );

    notifications::set_digest_snapshot(
        &mut conn,
        delivery_id,
        &serde_json::json!([]),
        "hash-1",
        None,
        now + Duration::seconds(5),
    )
    .await
    .expect("set_digest_snapshot");

    assert_eq!(
        notifications::get_digest_view_id(&mut conn, delivery_id)
            .await
            .expect("get_digest_view_id after clear"),
        None
    );

    // ON CONFLICT DO UPDATE поверх cancelled-строки обновляет digest_view_id на новый.
    sqlx::query("UPDATE notification_deliveries SET status = 'cancelled' WHERE id = $1")
        .bind(delivery_id)
        .execute(&mut *conn)
        .await
        .expect("cancel digest delivery");

    let new_view_id = Uuid::now_v7();
    let updated_now = now + Duration::seconds(10);
    let reinserted =
        notifications::insert_digest(&mut conn, &delivery, Some(new_view_id), updated_now)
            .await
            .expect("reinsert digest over cancelled");
    assert_eq!(reinserted, 1);
    assert_eq!(
        notifications::get_digest_view_id(&mut conn, delivery_id)
            .await
            .expect("get_digest_view_id after conflict update"),
        Some(new_view_id)
    );
    let status: String =
        sqlx::query_scalar("SELECT status::text FROM notification_deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_one(&mut *conn)
            .await
            .expect("status after conflict update");
    assert_eq!(status, "pending");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn is_digest_compatible_view_rejects_soft_deleted_shopping_list() {
    use tasklerq::domain::search::FilterSpec;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc
        .with_ymd_and_hms(2026, 11, 10, 10, 0, 0)
        .single()
        .expect("now");

    let mut conn = db.pool.acquire().await.expect("connection");
    let extra_shopping = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Shopping,
        "Дача покупки",
        now,
    )
    .await
    .expect("shopping list");
    lists::delete(
        &mut conn,
        household.household_id,
        extra_shopping.id,
        true,
        now,
    )
    .await
    .expect("soft delete shopping list");

    let spec = FilterSpec {
        list_id: Some(extra_shopping.id),
        ..FilterSpec::default()
    };
    let compatible = items::is_digest_compatible_view(&mut conn, household.household_id, &spec)
        .await
        .expect("is_digest_compatible_view");
    assert!(
        !compatible,
        "soft-deleted shopping list must still be rejected as incompatible with digest"
    );
}
