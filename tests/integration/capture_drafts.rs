//! Интеграционные тесты черновиков capture: TTL, правка, подтверждение и
//! идемпотентность.

use crate::support;

use chrono::{DateTime, Duration, TimeZone, Utc};
use sqlx::{Acquire, PgPool};
use tasklerq::capture::draft::{self, DraftError, DueChoice, ItemEdit, NewCapture};
use tasklerq::capture::schema::{Clarification, ClarificationTopic, ParsedResponse, RawItem};
use tasklerq::capture::validate::{ASSIGNEE_AMBIGUOUS, DATE_MISSING};
use tasklerq::domain::error::DomainError;
use tasklerq::domain::models::{CaptureMode, CaptureSource, DraftStatus, Field, ListKind};
use tasklerq::storage::repositories::drafts;
use uuid::Uuid;

use support::TestHousehold;

fn raw(title: &str, kind: ListKind) -> RawItem {
    RawItem {
        target_kind: kind,
        target_list: None,
        title: title.to_owned(),
        notes: None,
        due_date: None,
        due_time: None,
        all_day: false,
        end_date: None,
        end_time: None,
        date_error: Vec::new(),
        priority: None,
        assignee: None,
        assignee_id: None,
        category_id: Field::Missing,
        tags: Vec::new(),
        quantity: None,
        unit: None,
        subtasks: Vec::new(),
        recurrence: None,
    }
}

fn capture(household: &TestHousehold, items: Vec<RawItem>) -> NewCapture {
    NewCapture {
        id: None,
        household_id: household.household_id,
        user_id: Some(household.owner_id),
        chat_id: Some(1),
        source: CaptureSource::Telegram,
        mode: CaptureMode::Draft,
        idempotency_key: None,
        request_hash: None,
        raw_text: "завтра позвонить маме и купить молоко".to_owned(),
        parsed: ParsedResponse {
            items,
            clarifications: Vec::new(),
        },
        fallback: false,
        prompt_version: Some("capture-v1".into()),
    }
}

fn telegram_capture(
    household: &TestHousehold,
    chat_id: i64,
    user_id: Uuid,
    raw_text: &str,
    items: Vec<RawItem>,
) -> NewCapture {
    NewCapture {
        id: None,
        household_id: household.household_id,
        user_id: Some(user_id),
        chat_id: Some(chat_id),
        source: CaptureSource::Telegram,
        mode: CaptureMode::Draft,
        idempotency_key: None,
        request_hash: None,
        raw_text: raw_text.to_owned(),
        parsed: ParsedResponse {
            items,
            clarifications: Vec::new(),
        },
        fallback: false,
        prompt_version: Some("capture-v1".into()),
    }
}

async fn item_count(pool: &PgPool, household: &TestHousehold) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM items WHERE household_id = $1")
        .bind(household.household_id)
        .fetch_one(pool)
        .await
        .expect("count items")
}

fn date_in_days(now: DateTime<Utc>, days: i64) -> String {
    (now + Duration::days(days)).format("%Y-%m-%d").to_string()
}

async fn two_item_draft(pool: &PgPool, household: &TestHousehold, now: DateTime<Utc>) -> Uuid {
    let mut call = raw("Позвонить маме", ListKind::Tasks);
    call.due_date = Some(date_in_days(now, 1));
    call.due_time = Some("18:00".into());
    let mut milk = raw("Молоко", ListKind::Shopping);
    milk.quantity = Some(2.0);
    milk.unit = Some("л".into());

    let mut conn = pool.acquire().await.expect("connection");
    draft::create(&mut conn, capture(household, vec![call, milk]), now)
        .await
        .expect("draft")
        .id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft_lives_fifteen_minutes_and_hides_nothing_until_confirmed() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let stored = drafts::get(&mut conn, household.household_id, id)
        .await
        .expect("draft");
    assert_eq!(stored.status, DraftStatus::Pending);
    assert_eq!(stored.expires_at - stored.created_at, Duration::minutes(15));
    assert_eq!(item_count(&db.pool, &household).await, 0);

    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");
    assert!(view.is_open(now));
    assert!(view.validated.is_valid());
    assert_eq!(view.validated.items.len(), 2);
    assert!(!view.is_open(now + Duration::minutes(15)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirm_creates_every_item_once_and_links_them_to_the_capture() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let confirmed = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now + Duration::minutes(1),
    )
    .await
    .expect("confirm");

    assert!(!confirmed.replayed);
    assert_eq!(confirmed.items.len(), 2);
    assert_eq!(confirmed.items[0].list_id, household.tasks_list_id);
    assert_eq!(confirmed.items[1].list_id, household.shopping_list_id);
    assert_eq!(confirmed.items[1].quantity, Some(2.0));
    assert!(
        confirmed
            .items
            .iter()
            .all(|item| item.capture_id == Some(id))
    );
    assert_eq!(item_count(&db.pool, &household).await, 2);

    let stored = drafts::get(&mut conn, household.household_id, id)
        .await
        .expect("draft");
    assert_eq!(stored.status, DraftStatus::Applied);
    assert!(stored.applied_at.is_some());

    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM item_events WHERE household_id = $1 AND event_type = 'created'",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("events");
    assert_eq!(events, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_from_the_capture_is_stored_and_created_on_confirm() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let mut event = raw("Маникюр", ListKind::Events);
    event.due_date = Some(date_in_days(now, 1));
    event.due_time = Some("14:00".into());
    event.end_time = Some("15:30".into());

    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, capture(&household, vec![event]), now)
        .await
        .expect("draft")
        .id;

    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");
    assert!(
        view.validated.is_valid(),
        "{:?}",
        view.validated.items[0].errors
    );
    let item = view.validated.items[0].item.as_ref().expect("valid event");
    assert_eq!(item.list_id, household.events_list_id);
    assert!(item.due_at.is_some());
    assert!(item.end_at.is_some());
    assert_eq!(item_count(&db.pool, &household).await, 0);

    let confirmed = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now + Duration::minutes(1),
    )
    .await
    .expect("confirm");

    assert_eq!(confirmed.items.len(), 1);
    assert_eq!(confirmed.items[0].list_id, household.events_list_id);
    assert!(confirmed.items[0].end_at.is_some());
    assert_eq!(item_count(&db.pool, &household).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_without_a_start_stays_a_draft_with_a_date_question() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let event = raw("Встреча с Петей", ListKind::Events);

    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, capture(&household, vec![event]), now)
        .await
        .expect("draft")
        .id;

    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");
    let item = &view.validated.items[0];
    assert_eq!(
        item.errors
            .iter()
            .map(|error| error.code)
            .collect::<Vec<_>>(),
        [DATE_MISSING]
    );
    assert!(item.has_date_question());
    assert!(item.item.is_none(), "the event must not be created yet");
    assert_eq!(item_count(&db.pool, &household).await, 0);
    assert!(matches!(
        draft::confirm(
            &mut conn,
            household.household_id,
            &household.owner(),
            id,
            now + Duration::minutes(1),
        )
        .await,
        Err(DraftError::Invalid(ref invalid)) if invalid == &vec![0]
    ));
    assert_eq!(item_count(&db.pool, &household).await, 0);

    // Ответ на вопрос о дате делает событие валидным; только после него его
    // можно создать.
    let view = draft::answer_due_date(
        &mut conn,
        household.household_id,
        id,
        0,
        DueChoice::Tomorrow,
        now + Duration::minutes(2),
    )
    .await
    .expect("answer");
    assert!(
        view.validated.is_valid(),
        "{:?}",
        view.validated.items[0].errors
    );
    assert!(!view.validated.items[0].has_date_question());
    assert_eq!(
        view.validated.items[0].list_id,
        Some(household.events_list_id)
    );

    let confirmed = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now + Duration::minutes(3),
    )
    .await
    .expect("confirm");
    assert_eq!(confirmed.items.len(), 1);
    assert_eq!(confirmed.items[0].list_id, household.events_list_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_confirm_returns_the_first_result_without_duplicates() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;

    let mut conn = db.pool.acquire().await.expect("connection");
    let first = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now,
    )
    .await
    .expect("first");
    // Повтор позже срока жизни тоже возвращает результат первого.
    let second = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now + Duration::hours(1),
    )
    .await
    .expect("second");

    assert!(second.replayed);
    let ids = |items: &[tasklerq::domain::models::Item]| {
        items.iter().map(|item| item.id).collect::<Vec<_>>()
    };
    assert_eq!(ids(&first.items), ids(&second.items));
    assert_eq!(item_count(&db.pool, &household).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_confirms_create_items_only_once() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;

    let mut tasks = Vec::new();
    for _ in 0..4 {
        let pool = db.pool.clone();
        tasks.push(tokio::spawn(async move {
            let mut conn = pool.acquire().await.expect("connection");
            draft::confirm(
                &mut conn,
                household.household_id,
                &household.owner(),
                id,
                now,
            )
            .await
            .expect("confirm")
        }));
    }
    let mut replayed = 0;
    for task in tasks {
        let confirmed = task.await.expect("task");
        assert_eq!(confirmed.items.len(), 2);
        replayed += usize::from(confirmed.replayed);
    }

    assert_eq!(replayed, 3, "exactly one call creates the items");
    assert_eq!(item_count(&db.pool, &household).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_item_blocks_saving_until_it_is_fixed_or_removed() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    let mut past = raw("Оплатить счёт", ListKind::Tasks);
    past.due_date = Some(date_in_days(now, -3));
    let good = raw("Молоко", ListKind::Shopping);
    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, capture(&household, vec![past, good]), now)
        .await
        .expect("draft")
        .id;

    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");
    assert_eq!(view.validated.items[0].errors[0].code, "date_past");
    assert!(view.validated.items[1].is_valid());

    let blocked = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now,
    )
    .await
    .expect_err("invalid draft must not be saved");
    assert!(matches!(blocked, DraftError::Invalid(ref items) if items == &[0]));
    assert_eq!(item_count(&db.pool, &household).await, 0);

    let fixed = draft::edit_item(
        &mut conn,
        household.household_id,
        id,
        0,
        ItemEdit {
            due_date: Field::Value(date_in_days(now, 2)),
            ..ItemEdit::default()
        },
        now,
    )
    .await
    .expect("edit");
    assert!(fixed.validated.is_valid());

    let confirmed = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now,
    )
    .await
    .expect("confirm");
    assert_eq!(confirmed.items.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_items_edits_the_draft_and_an_empty_draft_cannot_be_saved() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let view = draft::remove_item(&mut conn, household.household_id, id, 0, now)
        .await
        .expect("remove");
    assert_eq!(view.validated.items.len(), 1);
    assert_eq!(view.validated.items[0].title, "Молоко");

    let missing = draft::remove_item(&mut conn, household.household_id, id, 5, now)
        .await
        .expect_err("no such item");
    assert!(matches!(missing, DraftError::NoSuchItem(5)));

    draft::remove_item(&mut conn, household.household_id, id, 0, now)
        .await
        .expect("remove last");
    let empty = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now,
    )
    .await
    .expect_err("empty draft");
    assert!(matches!(empty, DraftError::Invalid(ref items) if items.is_empty()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_replaces_fields_and_clears_time_with_the_date() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let view = draft::edit_item(
        &mut conn,
        household.household_id,
        id,
        0,
        ItemEdit {
            title: Some("  Позвонить бабушке\u{0} ".into()),
            due_date: Field::Null,
            ..ItemEdit::default()
        },
        now,
    )
    .await
    .expect("edit");

    let edited = &view.validated.items[0];
    assert!(edited.is_valid(), "{:?}", edited.errors);
    assert_eq!(edited.title, "Позвонить бабушке");
    let item = edited.item.as_ref().expect("item");
    assert!(item.due_at.is_none() && item.due_date.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_draft_is_rejected_and_creates_nothing() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let late = now + Duration::minutes(16);
    let confirm = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        late,
    )
    .await
    .expect_err("expired");
    assert!(matches!(confirm, DraftError::Expired));
    let edit = draft::remove_item(&mut conn, household.household_id, id, 0, late)
        .await
        .expect_err("expired");
    assert!(matches!(edit, DraftError::Expired));
    assert_eq!(item_count(&db.pool, &household).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_draft_creates_nothing_and_cancel_is_repeatable() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    draft::cancel(&mut conn, household.household_id, id, now)
        .await
        .expect("cancel");
    draft::cancel(&mut conn, household.household_id, id, now)
        .await
        .expect("repeated cancel");
    let stored = drafts::get(&mut conn, household.household_id, id)
        .await
        .expect("draft");
    assert_eq!(stored.status, DraftStatus::Cancelled);

    let confirm = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now,
    )
    .await
    .expect_err("cancelled");
    assert!(matches!(confirm, DraftError::Cancelled));
    assert_eq!(item_count(&db.pool, &household).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn applied_draft_cannot_be_cancelled_or_edited() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;
    let mut conn = db.pool.acquire().await.expect("connection");
    draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now,
    )
    .await
    .expect("confirm");

    let cancel = draft::cancel(&mut conn, household.household_id, id, now)
        .await
        .expect_err("applied");
    assert!(matches!(cancel, DraftError::Applied));
    let edit = draft::remove_item(&mut conn, household.household_id, id, 0, now)
        .await
        .expect_err("applied");
    assert!(matches!(edit, DraftError::Applied));
    assert_eq!(item_count(&db.pool, &household).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failure_in_the_middle_rolls_back_every_item() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    // Триггер ломает вставку только для этого названия; база отдельная, потому
    // что DDL на `items` подвесил бы параллельные тесты общей базы.
    let marker = format!("boom-{}", Uuid::now_v7());
    let suffix = marker.replace('-', "_");
    sqlx::query(&format!(
        "CREATE FUNCTION fail_{suffix}() RETURNS trigger AS $$
         BEGIN
             IF NEW.title = '{marker}' THEN
                 RAISE EXCEPTION 'forced failure';
             END IF;
             RETURN NEW;
         END $$ LANGUAGE plpgsql"
    ))
    .execute(&db.pool)
    .await
    .expect("function");
    sqlx::query(&format!(
        "CREATE TRIGGER fail_{suffix} BEFORE INSERT ON items
         FOR EACH ROW EXECUTE FUNCTION fail_{suffix}()"
    ))
    .execute(&db.pool)
    .await
    .expect("trigger");

    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(
        &mut conn,
        capture(
            &household,
            vec![
                raw("Первая", ListKind::Tasks),
                raw("Вторая", ListKind::Tasks),
                raw(&marker, ListKind::Tasks),
            ],
        ),
        now,
    )
    .await
    .expect("draft")
    .id;

    let result = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now,
    )
    .await;
    sqlx::query(&format!("DROP TRIGGER fail_{suffix} ON items"))
        .execute(&db.pool)
        .await
        .expect("drop trigger");
    sqlx::query(&format!("DROP FUNCTION fail_{suffix}()"))
        .execute(&db.pool)
        .await
        .expect("drop function");

    assert!(result.is_err(), "the last insert must fail");
    assert_eq!(item_count(&db.pool, &household).await, 0);
    let stored = drafts::get(&mut conn, household.household_id, id)
        .await
        .expect("draft");
    assert_eq!(stored.status, DraftStatus::Pending);

    // После устранения причины тот же черновик подтверждается целиком.
    let retried = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now,
    )
    .await
    .expect("retry");
    assert_eq!(retried.items.len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_household_sees_the_draft_as_missing() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let stranger = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let view = draft::view(&mut conn, stranger.household_id, id, now).await;
    assert!(matches!(view, Err(DomainError::NotFound)));
    let confirm =
        draft::confirm(&mut conn, stranger.household_id, &stranger.owner(), id, now).await;
    assert!(matches!(
        confirm,
        Err(DraftError::Domain(DomainError::NotFound))
    ));
    let cancel = draft::cancel(&mut conn, stranger.household_id, id, now).await;
    assert!(matches!(
        cancel,
        Err(DraftError::Domain(DomainError::NotFound))
    ));
    assert_eq!(item_count(&db.pool, &household).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_removes_every_item_of_the_capture_once() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;
    let mut conn = db.pool.acquire().await.expect("connection");
    draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now,
    )
    .await
    .expect("confirm");

    let removed = draft::undo(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now + Duration::minutes(5),
    )
    .await
    .expect("undo");
    assert_eq!(removed.len(), 2);
    assert_eq!(item_count_live(&db.pool, &household).await, 0);

    // Повторная отмена ничего не делает.
    let again = draft::undo(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now + Duration::minutes(6),
    )
    .await
    .expect("repeated undo");
    assert!(again.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_is_closed_after_ten_minutes_or_when_an_item_was_changed() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let late = two_item_draft(&db.pool, &household, now).await;
    let changed = two_item_draft(&db.pool, &household, now).await;
    let mut conn = db.pool.acquire().await.expect("connection");
    for id in [late, changed] {
        draft::confirm(
            &mut conn,
            household.household_id,
            &household.owner(),
            id,
            now,
        )
        .await
        .expect("confirm");
    }

    let expired = draft::undo(
        &mut conn,
        household.household_id,
        &household.owner(),
        late,
        now + Duration::minutes(11),
    )
    .await
    .expect_err("window is closed");
    assert!(matches!(expired, DraftError::UndoExpired));

    let first = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM items WHERE capture_id = $1 ORDER BY created_at, id LIMIT 1",
    )
    .bind(changed)
    .fetch_one(&db.pool)
    .await
    .expect("item");
    sqlx::query("UPDATE items SET version = version + 1 WHERE id = $1")
        .bind(first)
        .execute(&db.pool)
        .await
        .expect("touch");
    let blocked = draft::undo(
        &mut conn,
        household.household_id,
        &household.owner(),
        changed,
        now + Duration::minutes(1),
    )
    .await
    .expect_err("item was changed");
    assert!(matches!(blocked, DraftError::Changed));
    assert_eq!(item_count_live(&db.pool, &household).await, 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_draft_cannot_be_undone() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let result = draft::undo(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now,
    )
    .await;

    assert!(matches!(result, Err(DraftError::NotApplied)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_an_item_revalidates_it() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let id = two_item_draft(&db.pool, &household, now).await;
    let mut conn = db.pool.acquire().await.expect("connection");

    let mut broken = raw("Позвонить маме", ListKind::Tasks);
    broken.due_date = Some(date_in_days(now, -4));
    let view = draft::replace_item(&mut conn, household.household_id, id, 0, broken, now)
        .await
        .expect("replace");
    assert_eq!(view.validated.items[0].errors[0].code, "date_past");
    assert_eq!(view.raw[0].title, "Позвонить маме");

    let mut chosen = raw("Позвонить маме", ListKind::Tasks);
    chosen.assignee_id = Some(household.member_id);
    let view = draft::replace_item(&mut conn, household.household_id, id, 0, chosen, now)
        .await
        .expect("replace");
    let item = view.validated.items[0].item.as_ref().expect("valid item");
    assert_eq!(item.assignee_user_id, Some(household.member_id));
}

async fn item_count_live(pool: &PgPool, household: &TestHousehold) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM items WHERE household_id = $1 AND deleted_at IS NULL")
        .bind(household.household_id)
        .fetch_one(pool)
        .await
        .expect("count live items")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn date_clarification_edits_the_draft_and_stops_after_three_answers() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let mut items = Vec::new();
    for n in 0..4 {
        let mut item = raw(&format!("Дело {n}"), ListKind::Tasks);
        item.due_date = Some(date_in_days(now, -2));
        items.push(item);
    }
    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, capture(&household, items), now)
        .await
        .expect("draft")
        .id;

    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");
    assert_eq!(view.validated.items[0].errors[0].code, "date_past");

    let view = draft::answer_due_date(
        &mut conn,
        household.household_id,
        id,
        0,
        DueChoice::Today,
        now,
    )
    .await
    .expect("answer 1");
    assert_eq!(view.clarifications_answered, 1);
    assert!(view.validated.items[0].is_valid());
    assert_eq!(view.validated.items[1].errors[0].code, "date_past");

    draft::answer_due_date(
        &mut conn,
        household.household_id,
        id,
        1,
        DueChoice::Today,
        now,
    )
    .await
    .expect("answer 2");
    let view = draft::answer_due_date(
        &mut conn,
        household.household_id,
        id,
        2,
        DueChoice::Today,
        now,
    )
    .await
    .expect("answer 3");
    assert_eq!(view.clarifications_answered, 3);
    assert_eq!(view.clarifications_left(), 0);

    let blocked = draft::answer_due_date(
        &mut conn,
        household.household_id,
        id,
        3,
        DueChoice::Today,
        now,
    )
    .await
    .expect_err("fourth answer");
    assert!(matches!(blocked, DraftError::ClarificationLimit));
    let stored = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");
    assert_eq!(stored.clarifications_answered, 3);
    assert_eq!(stored.validated.items[3].errors[0].code, "date_past");
}

/// Два участника с одинаковым именем: LLM не может выбрать одного.
async fn same_named_members(pool: &PgPool, household: &TestHousehold) {
    sqlx::query("UPDATE users SET display_name = 'Алексей' WHERE household_id = $1")
        .bind(household.household_id)
        .execute(pool)
        .await
        .expect("rename members");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telegram_draft_still_rejects_an_unknown_assignee() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let mut item = raw("Купить торт", ListKind::Shopping);
    item.assignee = Some("Мария".into());

    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, capture(&household, vec![item]), now)
        .await
        .expect("draft")
        .id;

    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");
    assert_eq!(view.validated.items[0].errors[0].code, "assignee_unknown");
    assert!(!view.validated.is_valid());

    let error = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now,
    )
    .await
    .expect_err("an unknown assignee must block confirmation");
    assert!(matches!(error, DraftError::Invalid(_)));
    assert_eq!(item_count(&db.pool, &household).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn assignee_answer_accepts_only_a_candidate_and_only_an_open_question() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    same_named_members(&db.pool, &household).await;
    let now = Utc::now();
    let mut item = raw("Купить торт", ListKind::Shopping);
    item.assignee = Some("Алексей".into());
    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, capture(&household, vec![item]), now)
        .await
        .expect("draft")
        .id;

    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");
    assert_eq!(view.validated.items[0].assignee_candidates.len(), 2);
    assert_eq!(view.validated.items[0].errors[0].code, ASSIGNEE_AMBIGUOUS);

    // Подделанный токен: участник не входит в неоднозначный набор.
    let outsider = Uuid::now_v7();
    let error = draft::answer_assignee(&mut conn, household.household_id, id, 0, outsider, now)
        .await
        .expect_err("outsider");
    assert!(matches!(error, DraftError::NoClarification));

    // Ответ не потратил попытку и не изменил черновик.
    let stored = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");
    assert_eq!(stored.clarifications_answered, 0);
    assert_eq!(stored.validated.items[0].errors[0].code, ASSIGNEE_AMBIGUOUS);

    // У элемента без вопроса ответ отклоняется и для исполнителя, и для даты.
    let plain = raw("Просто дело", ListKind::Tasks);
    let plain_id = draft::create(&mut conn, capture(&household, vec![plain]), now)
        .await
        .expect("plain draft")
        .id;
    let error = draft::answer_assignee(
        &mut conn,
        household.household_id,
        plain_id,
        0,
        household.member_id,
        now,
    )
    .await
    .expect_err("no assignee question");
    assert!(matches!(error, DraftError::NoClarification));

    let error = draft::answer_due_date(
        &mut conn,
        household.household_id,
        plain_id,
        0,
        DueChoice::Today,
        now,
    )
    .await
    .expect_err("no date question");
    assert!(matches!(error, DraftError::NoClarification));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn assignee_clarification_stops_after_three_answers() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    same_named_members(&db.pool, &household).await;
    let now = Utc::now();
    let items = (0..4)
        .map(|n| {
            let mut item = raw(&format!("Дело {n}"), ListKind::Tasks);
            item.assignee = Some("Алексей".into());
            item
        })
        .collect();
    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, capture(&household, items), now)
        .await
        .expect("draft")
        .id;

    for index in 0..3 {
        draft::answer_assignee(
            &mut conn,
            household.household_id,
            id,
            index,
            household.member_id,
            now,
        )
        .await
        .expect("answer");
    }
    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");
    assert_eq!(view.clarifications_left(), 0);
    assert!(view.validated.items[..3].iter().all(|item| item.is_valid()));
    assert_eq!(view.validated.items[3].errors[0].code, ASSIGNEE_AMBIGUOUS);

    let blocked = draft::answer_assignee(
        &mut conn,
        household.household_id,
        id,
        3,
        household.member_id,
        now,
    )
    .await
    .expect_err("fourth answer");
    assert!(matches!(blocked, DraftError::ClarificationLimit));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clarification_about_a_filled_field_is_dropped() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    let mut dated = raw("Позвонить", ListKind::Tasks);
    dated.due_date = Some(date_in_days(now, 1));
    let mut timed = raw("Купить молоко", ListKind::Shopping);
    timed.due_time = Some("18:00".into());
    let mut assigned = raw("Помыть посуду", ListKind::Tasks);
    assigned.assignee_id = Some(household.member_id);
    let mut listed = raw("Прочитать книгу", ListKind::Tasks);
    listed.target_list = Some("Задачи".into());
    let plain = raw("Полить цветы", ListKind::Tasks);

    let mut call = capture(&household, vec![dated, timed, assigned, listed, plain]);
    call.parsed.clarifications = vec![
        Clarification {
            item: 0,
            topic: ClarificationTopic::Date,
        },
        Clarification {
            item: 1,
            topic: ClarificationTopic::Time,
        },
        Clarification {
            item: 2,
            topic: ClarificationTopic::Assignee,
        },
        Clarification {
            item: 3,
            topic: ClarificationTopic::List,
        },
        Clarification {
            item: 4,
            topic: ClarificationTopic::Date,
        },
    ];
    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, call, now).await.expect("draft").id;

    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");

    assert_eq!(
        view.clarifications,
        [Clarification {
            item: 4,
            topic: ClarificationTopic::Date,
        }],
        "only the unanswered field of the plain item stays open"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editing_a_filled_field_closes_its_clarification() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    let mut call = capture(&household, vec![raw("Позвонить", ListKind::Tasks)]);
    call.parsed.clarifications = vec![Clarification {
        item: 0,
        topic: ClarificationTopic::Date,
    }];
    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, call, now).await.expect("draft").id;

    let view = draft::edit_item(
        &mut conn,
        household.household_id,
        id,
        0,
        ItemEdit {
            due_date: Field::Value(date_in_days(now, 1)),
            ..ItemEdit::default()
        },
        now,
    )
    .await
    .expect("edit");

    assert!(
        view.clarifications.is_empty(),
        "the user filled the date, the question is closed: {:?}",
        view.clarifications
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clarification_about_a_missing_item_is_dropped() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    let mut call = capture(&household, vec![raw("Позвонить", ListKind::Tasks)]);
    call.parsed.clarifications = vec![
        Clarification {
            item: 7,
            topic: ClarificationTopic::Date,
        },
        Clarification {
            item: 0,
            topic: ClarificationTopic::Date,
        },
    ];
    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, call, now).await.expect("draft").id;

    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");

    assert_eq!(
        view.clarifications,
        [Clarification {
            item: 0,
            topic: ClarificationTopic::Date,
        }]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draft_has_at_most_three_clarifications() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    let items = (0..5)
        .map(|n| raw(&format!("Дело {n}"), ListKind::Tasks))
        .collect();
    let mut call = capture(&household, items);
    call.parsed.clarifications = (0..5)
        .map(|item| Clarification {
            item,
            topic: ClarificationTopic::Date,
        })
        .collect();
    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, call, now).await.expect("draft").id;

    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");

    assert_eq!(view.clarifications.len(), 3);
    assert_eq!(
        view.clarifications
            .iter()
            .map(|clarification| clarification.item)
            .collect::<Vec<_>>(),
        [0, 1, 2]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn appended_clarifications_point_at_the_appended_items() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let chat = 4_100_007_i64;
    let mut conn = db.pool.acquire().await.expect("connection");

    let first = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat,
                household.owner_id,
                "два дела",
                vec![
                    raw("Первое", ListKind::Tasks),
                    raw("Второе", ListKind::Tasks),
                ],
            ),
            now,
        )
        .await
        .expect("first draft");
        tx.commit().await.expect("commit");
        draft
    };
    let mut appended = telegram_capture(
        &household,
        chat,
        household.owner_id,
        "третье",
        vec![raw("Третье", ListKind::Tasks)],
    );
    appended.parsed.clarifications = vec![Clarification {
        item: 0,
        topic: ClarificationTopic::Date,
    }];
    let second = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(&mut tx, appended, now + Duration::minutes(1))
            .await
            .expect("appended draft");
        tx.commit().await.expect("commit");
        draft
    };

    assert_eq!(second.id, first.id);
    let view = draft::view(
        &mut conn,
        household.household_id,
        first.id,
        now + Duration::minutes(1),
    )
    .await
    .expect("view");
    assert_eq!(
        view.clarifications,
        [Clarification {
            item: 2,
            topic: ClarificationTopic::Date,
        }],
        "the appended item is the third one in the draft"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_draft_with_string_clarifications_still_reads() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");

    // Черновик прежнего вида: у элемента ещё нет полей события и ошибок дат, а
    // уточнения — строки вопросов.
    let item = serde_json::json!({
        "target_kind": "tasks",
        "target_list": null,
        "title": "Позвонить маме",
        "notes": null,
        "due_date": null,
        "due_time": null,
        "priority": null,
        "assignee": null,
        "assignee_id": null,
        "tags": [],
        "quantity": null,
        "unit": null,
        "subtasks": [],
        "recurrence": null,
    });
    let parsed = serde_json::json!({
        "items": [item],
        "clarifications": ["Когда?", "Кому поручить?"],
        "clarifications_answered": 1,
    });
    let draft = drafts::insert(
        &mut conn,
        drafts::NewDraft {
            id: Uuid::now_v7(),
            household_id: household.household_id,
            user_id: Some(household.owner_id),
            chat_id: Some(1),
            source: CaptureSource::Telegram,
            mode: CaptureMode::Draft,
            idempotency_key: None,
            request_hash: None,
            raw_text: "позвонить маме".to_owned(),
            raw_parts: vec!["позвонить маме".to_owned()],
            parsed,
            fallback: false,
            prompt_version: Some("capture-v3".into()),
        },
        now,
    )
    .await
    .expect("old draft is stored");

    let view = draft::view(&mut conn, household.household_id, draft.id, now)
        .await
        .expect("old draft reads");

    assert_eq!(view.raw.len(), 1);
    assert_eq!(view.raw[0].title, "Позвонить маме");
    assert_eq!(view.clarifications_answered, 1);
    assert!(
        view.clarifications.is_empty(),
        "questions of the old format are dropped: {:?}",
        view.clarifications
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn date_answer_keeps_the_time_and_reports_it_when_it_has_passed() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    // 12:00 по Москве: время 18:00 ещё впереди, 10:00 уже прошло.
    let now = Utc.with_ymd_and_hms(2026, 3, 10, 9, 0, 0).unwrap();
    let today = now.with_timezone(&chrono_tz::Europe::Moscow).date_naive();
    let mut conn = db.pool.acquire().await.expect("connection");

    let mut future = raw("Позвонить", ListKind::Tasks);
    future.due_date = Some((today - Duration::days(2)).format("%Y-%m-%d").to_string());
    future.due_time = Some("18:00".into());
    let future_id = draft::create(&mut conn, capture(&household, vec![future]), now)
        .await
        .expect("draft")
        .id;
    let view = draft::answer_due_date(
        &mut conn,
        household.household_id,
        future_id,
        0,
        DueChoice::Today,
        now,
    )
    .await
    .expect("answer");
    assert_eq!(view.raw[0].due_time.as_deref(), Some("18:00"));
    assert!(view.validated.items[0].is_valid());

    let mut past = raw("Позвонить", ListKind::Tasks);
    past.due_date = Some((today - Duration::days(2)).format("%Y-%m-%d").to_string());
    past.due_time = Some("10:00".into());
    let past_id = draft::create(&mut conn, capture(&household, vec![past]), now)
        .await
        .expect("draft")
        .id;
    let view = draft::answer_due_date(
        &mut conn,
        household.household_id,
        past_id,
        0,
        DueChoice::Today,
        now,
    )
    .await
    .expect("answer");
    assert_eq!(view.raw[0].due_time.as_deref(), Some("10:00"));
    assert!(
        view.validated.items[0]
            .errors
            .iter()
            .any(|error| error.code == "time_past")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_telegram_parse_appends_to_the_pending_draft() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let chat = 4_100_001_i64;
    let mut conn = db.pool.acquire().await.expect("connection");

    let first = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat,
                household.owner_id,
                "купить хлеб",
                vec![raw("Хлеб", ListKind::Shopping)],
            ),
            now,
        )
        .await
        .expect("first draft");
        tx.commit().await.expect("commit");
        draft
    };
    let second = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat,
                household.owner_id,
                "купить молоко",
                vec![raw("Молоко", ListKind::Shopping)],
            ),
            now + Duration::minutes(1),
        )
        .await
        .expect("appended draft");
        tx.commit().await.expect("commit");
        draft
    };

    assert_eq!(second.id, first.id, "the same draft waits for confirmation");
    let stored = drafts::get(&mut conn, household.household_id, first.id)
        .await
        .expect("draft");
    assert_eq!(
        stored.raw_parts,
        vec!["купить хлеб".to_owned(), "купить молоко".to_owned()]
    );
    assert_eq!(stored.raw_text, "купить хлеб\nкупить молоко");

    let view = draft::view(
        &mut conn,
        household.household_id,
        first.id,
        now + Duration::minutes(1),
    )
    .await
    .expect("view");
    let titles: Vec<&str> = view
        .validated
        .items
        .iter()
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(titles, vec!["Хлеб", "Молоко"]);

    let confirmed = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        first.id,
        now + Duration::minutes(2),
    )
    .await
    .expect("confirm");
    assert_eq!(confirmed.items.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draft_over_twenty_items_or_two_thousand_chars_starts_a_new_one() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");

    let chat = 4_100_002_i64;
    let many: Vec<RawItem> = (0..19)
        .map(|n| raw(&format!("Дело {n}"), ListKind::Tasks))
        .collect();
    let first = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(&household, chat, household.owner_id, "девятнадцать", many),
            now,
        )
        .await
        .expect("first draft");
        tx.commit().await.expect("commit");
        draft
    };
    let extra: Vec<RawItem> = (0..3)
        .map(|n| raw(&format!("Новое {n}"), ListKind::Tasks))
        .collect();
    let second = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(&household, chat, household.owner_id, "ещё три", extra),
            now + Duration::minutes(1),
        )
        .await
        .expect("second draft");
        tx.commit().await.expect("commit");
        draft
    };
    assert_ne!(second.id, first.id, "the item limit starts a new draft");
    let old = drafts::get(&mut conn, household.household_id, first.id)
        .await
        .expect("old draft");
    assert_eq!(old.status, DraftStatus::Pending);
    let old_view = draft::view(
        &mut conn,
        household.household_id,
        first.id,
        now + Duration::minutes(1),
    )
    .await
    .expect("old view");
    assert_eq!(old_view.validated.items.len(), 19);
    let new_view = draft::view(
        &mut conn,
        household.household_id,
        second.id,
        now + Duration::minutes(1),
    )
    .await
    .expect("new view");
    assert_eq!(new_view.validated.items.len(), 3);

    // Текст длиннее 2000 символов по сумме частей — тоже новый черновик.
    let chat = 4_100_003_i64;
    let long = "а".repeat(1995);
    let text_first = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat,
                household.owner_id,
                &long,
                vec![raw("Длинная", ListKind::Tasks)],
            ),
            now,
        )
        .await
        .expect("long draft");
        tx.commit().await.expect("commit");
        draft
    };
    let text_second = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat,
                household.owner_id,
                &"б".repeat(5),
                vec![raw("Короткая", ListKind::Tasks)],
            ),
            now + Duration::minutes(1),
        )
        .await
        .expect("text limit draft");
        tx.commit().await.expect("commit");
        draft
    };
    assert_ne!(
        text_second.id, text_first.id,
        "the character limit starts a new draft"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_telegram_parses_finishing_together_share_one_draft() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let chat = 4_100_004_i64;
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));

    let mut tasks = Vec::new();
    for (index, title) in ["Первый", "Второй"].into_iter().enumerate() {
        let pool = db.pool.clone();
        let barrier = barrier.clone();
        let capture = telegram_capture(
            &household,
            chat,
            household.owner_id,
            title,
            vec![raw(title, ListKind::Tasks)],
        );
        tasks.push(tokio::spawn(async move {
            let mut conn = pool.acquire().await.expect("connection");
            let mut tx = conn.begin().await.expect("transaction");
            barrier.wait().await;
            let draft =
                draft::append_or_create(&mut tx, capture, now + Duration::seconds(index as i64))
                    .await
                    .expect("draft");
            tx.commit().await.expect("commit");
            draft.id
        }));
    }
    let mut ids = Vec::new();
    for task in tasks {
        ids.push(task.await.expect("task"));
    }

    assert_eq!(ids[0], ids[1], "both parses land in the same draft");
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM capture_drafts
         WHERE household_id = $1 AND chat_id = $2 AND status = 'pending'",
    )
    .bind(household.household_id)
    .bind(chat)
    .fetch_one(&db.pool)
    .await
    .expect("pending drafts");
    assert_eq!(pending, 1, "the race must not create two drafts");

    let mut conn = db.pool.acquire().await.expect("connection");
    let view = draft::view(
        &mut conn,
        household.household_id,
        ids[0],
        now + Duration::seconds(2),
    )
    .await
    .expect("view");
    let mut titles: Vec<&str> = view
        .validated
        .items
        .iter()
        .map(|item| item.title.as_str())
        .collect();
    titles.sort_unstable();
    assert_eq!(titles, vec!["Второй", "Первый"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn appending_extends_the_draft_for_fifteen_minutes() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let chat = 4_100_005_i64;
    let mut conn = db.pool.acquire().await.expect("connection");

    let first = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat,
                household.owner_id,
                "первое",
                vec![raw("Первое", ListKind::Tasks)],
            ),
            now,
        )
        .await
        .expect("first");
        tx.commit().await.expect("commit");
        draft
    };
    let first_ttl = first.expires_at - now;
    assert!(
        (first_ttl - Duration::minutes(15)).num_milliseconds().abs() < 1000,
        "the first draft lives fifteen minutes: {first_ttl}"
    );

    let appended_at = now + Duration::minutes(14);
    let second = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat,
                household.owner_id,
                "второе",
                vec![raw("Второе", ListKind::Tasks)],
            ),
            appended_at,
        )
        .await
        .expect("second");
        tx.commit().await.expect("commit");
        draft
    };
    assert_eq!(second.id, first.id);
    let appended_ttl = second.expires_at - appended_at;
    assert!(
        (appended_ttl - Duration::minutes(15))
            .num_milliseconds()
            .abs()
            < 1000,
        "appending extends the draft for fifteen minutes: {appended_ttl}"
    );

    let view = draft::view(
        &mut conn,
        household.household_id,
        first.id,
        now + Duration::minutes(28),
    )
    .await
    .expect("view");
    assert!(view.is_open(now + Duration::minutes(28)));
    assert!(!view.is_open(now + Duration::minutes(29)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_draft_of_another_chat_or_user_is_not_appended() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let chat = 4_100_006_i64;
    let mut conn = db.pool.acquire().await.expect("connection");

    let first = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat,
                household.owner_id,
                "первое",
                vec![raw("Первое", ListKind::Tasks)],
            ),
            now,
        )
        .await
        .expect("first");
        tx.commit().await.expect("commit");
        draft
    };

    let other_chat = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat + 1,
                household.owner_id,
                "другой чат",
                vec![raw("Другой чат", ListKind::Tasks)],
            ),
            now,
        )
        .await
        .expect("other chat");
        tx.commit().await.expect("commit");
        draft
    };
    assert_ne!(other_chat.id, first.id);

    let other_user = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat,
                household.member_id,
                "другой пользователь",
                vec![raw("Другой пользователь", ListKind::Tasks)],
            ),
            now,
        )
        .await
        .expect("other user");
        tx.commit().await.expect("commit");
        draft
    };
    assert_ne!(other_user.id, first.id);

    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM capture_drafts
         WHERE household_id = $1 AND status = 'pending'",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("pending drafts");
    assert_eq!(pending, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_draft_without_parts_appends_its_raw_text_as_the_first_part() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let chat = 4_100_007_i64;
    let mut conn = db.pool.acquire().await.expect("connection");

    let id = draft::create(
        &mut conn,
        telegram_capture(
            &household,
            chat,
            household.owner_id,
            "старый текст",
            vec![raw("Старое", ListKind::Tasks)],
        ),
        now,
    )
    .await
    .expect("old draft")
    .id;
    sqlx::query("UPDATE capture_drafts SET raw_parts = '{}' WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .expect("clear parts like an old row");

    let appended = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat,
                household.owner_id,
                "новый текст",
                vec![raw("Новое", ListKind::Tasks)],
            ),
            now + Duration::minutes(1),
        )
        .await
        .expect("append");
        tx.commit().await.expect("commit");
        draft
    };

    assert_eq!(appended.id, id);
    let stored = drafts::get(&mut conn, household.household_id, id)
        .await
        .expect("draft");
    assert_eq!(
        stored.raw_parts,
        vec!["старый текст".to_owned(), "новый текст".to_owned()]
    );
    assert_eq!(stored.raw_text, "старый текст\nновый текст");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_appended_item_does_not_break_the_existing_draft() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let chat = 4_100_008_i64;
    let mut conn = db.pool.acquire().await.expect("connection");

    let first = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat,
                household.owner_id,
                "купить хлеб",
                vec![raw("Хлеб", ListKind::Shopping)],
            ),
            now,
        )
        .await
        .expect("first");
        tx.commit().await.expect("commit");
        draft
    };

    let mut broken = raw("Просроченная", ListKind::Tasks);
    broken.due_date = Some(date_in_days(now, -3));
    let second = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(
            &mut tx,
            telegram_capture(
                &household,
                chat,
                household.owner_id,
                "просроченная задача",
                vec![broken],
            ),
            now + Duration::minutes(1),
        )
        .await
        .expect("append");
        tx.commit().await.expect("commit");
        draft
    };
    assert_eq!(second.id, first.id);

    let view = draft::view(
        &mut conn,
        household.household_id,
        first.id,
        now + Duration::minutes(1),
    )
    .await
    .expect("view");
    assert_eq!(view.validated.items.len(), 2);
    assert!(view.validated.items[0].is_valid());
    assert_eq!(view.validated.items[1].errors[0].code, "date_past");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_clarifications_are_one_question() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    let mut call = capture(&household, vec![raw("Позвонить", ListKind::Tasks)]);
    call.parsed.clarifications = vec![
        Clarification {
            item: 0,
            topic: ClarificationTopic::Date,
        },
        Clarification {
            item: 0,
            topic: ClarificationTopic::Date,
        },
        Clarification {
            item: 0,
            topic: ClarificationTopic::Date,
        },
    ];
    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, call, now).await.expect("draft").id;

    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");

    assert_eq!(
        view.clarifications,
        [Clarification {
            item: 0,
            topic: ClarificationTopic::Date,
        }],
        "three identical questions must not take the whole limit"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn appended_clarifications_fit_after_stale_ones_are_dropped() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();
    let chat = 4_100_011_i64;
    let mut conn = db.pool.acquire().await.expect("connection");

    // Три вопроса о списке при уже названном существующем списке: при создании
    // без контекста они считаются открытыми и занимают весь лимит.
    let mut items = Vec::new();
    for title in ["Первое", "Второе", "Третье"] {
        let mut item = raw(title, ListKind::Tasks);
        item.target_list = Some("Задачи".into());
        items.push(item);
    }
    let mut first = telegram_capture(&household, chat, household.owner_id, "три дела", items);
    first.parsed.clarifications = vec![
        Clarification {
            item: 0,
            topic: ClarificationTopic::List,
        },
        Clarification {
            item: 1,
            topic: ClarificationTopic::List,
        },
        Clarification {
            item: 2,
            topic: ClarificationTopic::List,
        },
    ];
    let draft = {
        let mut tx = conn.begin().await.expect("transaction");
        let draft = draft::append_or_create(&mut tx, first, now)
            .await
            .expect("first draft");
        tx.commit().await.expect("commit");
        draft
    };

    let mut appended = telegram_capture(
        &household,
        chat,
        household.owner_id,
        "четвёртое",
        vec![raw("Четвёртое", ListKind::Tasks)],
    );
    appended.parsed.clarifications = vec![Clarification {
        item: 0,
        topic: ClarificationTopic::Date,
    }];
    {
        let mut tx = conn.begin().await.expect("transaction");
        let second = draft::append_or_create(&mut tx, appended, now + Duration::minutes(1))
            .await
            .expect("appended draft");
        tx.commit().await.expect("commit");
        assert_eq!(second.id, draft.id);
    }

    let view = draft::view(
        &mut conn,
        household.household_id,
        draft.id,
        now + Duration::minutes(1),
    )
    .await
    .expect("view");
    assert_eq!(
        view.clarifications,
        [Clarification {
            item: 3,
            topic: ClarificationTopic::Date,
        }],
        "stale list questions must free the limit for the appended one"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_list_name_does_not_close_the_list_question() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    let mut item = raw("Позвонить", ListKind::Tasks);
    item.target_list = Some("Несуществующий".into());
    let mut call = capture(&household, vec![item]);
    call.parsed.clarifications = vec![Clarification {
        item: 0,
        topic: ClarificationTopic::List,
    }];
    let mut conn = db.pool.acquire().await.expect("connection");
    let id = draft::create(&mut conn, call, now).await.expect("draft").id;

    let view = draft::view(&mut conn, household.household_id, id, now)
        .await
        .expect("view");
    assert_eq!(
        view.clarifications,
        [Clarification {
            item: 0,
            topic: ClarificationTopic::List,
        }],
        "an unknown list name must leave the question open"
    );

    let view = draft::answer_list(
        &mut conn,
        household.household_id,
        id,
        0,
        household.tasks_list_id,
        now,
    )
    .await
    .expect("list answer");

    assert!(
        view.clarifications.is_empty(),
        "the chosen list closes the question: {:?}",
        view.clarifications
    );
    assert_eq!(
        view.raw[0].target_list.as_deref(),
        Some("Задачи"),
        "the answer replaces the unknown name"
    );
    assert!(
        !view.validated.items[0].list_auto_selected,
        "the chosen list is not an automatic fallback"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirm_degrades_deleted_shopping_category_to_missing() {
    use tasklerq::storage::repositories::shopping;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let now = Utc::now();

    let mut conn = db.pool.acquire().await.expect("connection");
    let existing_cat =
        shopping::create_category(&mut conn, household.household_id, "Фермерское", now)
            .await
            .expect("create existing category");
    let deleted_cat =
        shopping::create_category(&mut conn, household.household_id, "Временный отдел", now)
            .await
            .expect("create category to delete");
    shopping::delete_category(
        &mut conn,
        household.household_id,
        deleted_cat.id,
        now + Duration::seconds(1),
    )
    .await
    .expect("delete category");
    let foreign_cat =
        shopping::create_category(&mut conn, foreign.household_id, "Чужой отдел", now)
            .await
            .expect("create foreign category");

    let mut milk = raw("Молоко", ListKind::Shopping);
    milk.category_id = Field::Value(deleted_cat.id);
    let mut cheese = raw("Сыр фермерский", ListKind::Shopping);
    cheese.category_id = Field::Value(existing_cat.id);
    let mut tea = raw("Чай", ListKind::Shopping);
    tea.category_id = Field::Value(foreign_cat.id);

    let id = draft::create(&mut conn, capture(&household, vec![milk, cheese, tea]), now)
        .await
        .expect("draft")
        .id;

    let confirmed = draft::confirm(
        &mut conn,
        household.household_id,
        &household.owner(),
        id,
        now + Duration::minutes(1),
    )
    .await
    .expect("confirm must degrade deleted/foreign categories and keep existing ones");

    assert!(!confirmed.replayed);
    assert_eq!(confirmed.items.len(), 3);
    assert_eq!(confirmed.items[0].title, "Молоко");
    assert_eq!(confirmed.items[0].category_id, None);
    assert_eq!(confirmed.items[1].title, "Сыр фермерский");
    assert_eq!(confirmed.items[1].category_id, Some(existing_cat.id));
    assert_eq!(confirmed.items[2].title, "Чай");
    assert_eq!(confirmed.items[2].category_id, None);
}
