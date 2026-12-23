//! Примеры запросов из `docs/ha-api.md`, разделы 4.2, 4.4, 6 и 7.1.
//!
//! Каждый пример отправляется тестовому серверу, чтобы документ не разошёлся с
//! кодом. Проверяются статус и ключевые поля ответа, описанные в документе.

use crate::support;

use std::sync::Arc;

use axum::Router;
use axum::http::{Method, StatusCode};
use chrono::{Timelike, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use tasklerq::config::CaptureConfig;
use tasklerq::domain::models::{ListKind, RecurrenceFreq};
use tasklerq::http::api::capture::CaptureState;
use tasklerq::http::router::{AppState, build_router};
use tasklerq::llm::{LlmHandle, LlmSnapshot};
use tasklerq::security_audit::Audit;
use uuid::Uuid;

use support::{date, utc};

fn capture_app(pool: &PgPool, ai: Arc<support::llm::BackendDouble>) -> Router {
    let config = CaptureConfig {
        enabled: true,
        voice_timeout_ms: 8_000,
        voice_fallback_raw: true,
        rate_limit_per_min: 10,
        max_text_chars: 2_000,
    };
    build_router(
        AppState::new(pool.clone(), Audit::new(pool.clone())).with_capture(CaptureState::new(
            config,
            LlmHandle::new(LlmSnapshot::for_tests_without_settings(
                Some(Arc::new(support::llm::chain(ai, None))),
                200,
            )),
        )),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_lists_creates_an_events_list() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists",
        Some(&token),
        Some(json!({"kind": "events", "name": "Школа"})),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["kind"], "events");
    assert_eq!(body["name"], "Школа");
    assert_eq!(body["is_default"], false);
    assert_eq!(body["is_archived"], false);
    assert_eq!(
        body["position"], 3,
        "the three default lists take positions 0..2"
    );
    assert_eq!(body["deleted_at"], Value::Null);

    let mut conn = db.pool.acquire().await.expect("connection");
    let lists = tasklerq::storage::repositories::lists::list(&mut conn, household.household_id)
        .await
        .expect("lists");
    assert!(
        lists
            .iter()
            .any(|list| list.kind == ListKind::Events && list.name == "Школа")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_item_creates_a_timed_event_with_end() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, body) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.events_list_id),
        Some(&token),
        Some(json!({
            "title": "Маникюр",
            "due_at": "2026-11-11T14:00:00+03:00",
            "end_at": "2026-11-11T15:30:00+03:00"
        })),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["list_id"], household.events_list_id.to_string());
    assert_eq!(body["title"], "Маникюр");
    assert_eq!(body["status"], "open");
    assert_eq!(body["priority"], "normal");
    assert_eq!(body["due_at"], "2026-11-11T11:00:00Z");
    assert_eq!(body["due_date"], Value::Null);
    assert_eq!(body["end_at"], "2026-11-11T12:30:00Z");
    assert_eq!(body["end_date"], Value::Null);
    assert_eq!(body["quantity"], Value::Null);
    assert_eq!(body["unit"], Value::Null);
    assert_eq!(body["version"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_item_creates_a_multi_day_event() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, body) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.events_list_id),
        Some(&token),
        Some(json!({"title": "Отпуск", "due_date": "2027-03-05", "end_date": "2027-03-10"})),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["due_date"], "2027-03-05");
    assert_eq!(body["end_date"], "2027-03-10");
    assert_eq!(body["due_at"], Value::Null);
    assert_eq!(body["end_at"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_item_event_without_start_is_rejected() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, body) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.events_list_id),
        Some(&token),
        Some(json!({"title": "Без начала"})),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");
    assert_eq!(
        body["error"]["message"],
        "an event must have due_at or due_date"
    );
    assert!(body["error"]["details"].is_object());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patch_item_shifts_the_event_end_with_its_start() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, created) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.events_list_id),
        Some(&token),
        Some(json!({
            "title": "Маникюр",
            "due_at": "2026-11-11T14:00:00+03:00",
            "end_at": "2026-11-11T15:30:00+03:00"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let item_id = created["id"].as_str().expect("item id");

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({"version": 1, "due_at": "2026-11-12T16:00:00+03:00"})),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["due_at"], "2026-11-12T13:00:00Z");
    assert_eq!(
        body["end_at"], "2026-11-12T14:30:00Z",
        "the end is shifted by the same two hours"
    );
    assert_eq!(body["version"], 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_capture_creates_the_documented_event_example() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token = support::issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let school = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO lists (id, household_id, kind, name, is_default, position, created_at, updated_at)
         VALUES ($1, $2, 'events', 'Школа', false, 10, now(), now())",
    )
    .bind(school)
    .bind(household.household_id)
    .execute(&db.pool)
    .await
    .expect("school list");
    let ai = support::llm::BackendDouble::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::with(
            support::llm::v4::with(
                support::llm::v4::event("Собрание в школе"),
                "date",
                support::llm::v4::date_weekday("thursday", false),
            ),
            "time",
            json!("18:30"),
        ),
    ]))]);
    let app = capture_app(&db.pool, ai);

    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({
            "text": "собрание в школе в четверг в 18:30",
            "source": "ha_voice",
            "mode": "auto",
            "list_id": school
        })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "applied");
    assert_eq!(body["fallback"], false);
    assert_eq!(body["speech"], "Добавил событие: Собрание в школе.");
    assert_eq!(body["items"][0]["title"], "Собрание в школе");
    assert_eq!(body["items"][0]["list_id"], school.to_string());
    assert_eq!(body["items"][0]["kind"], "events");
    assert_eq!(body["items"][0]["due_date"], Value::Null);
    assert!(body["items"][0]["due_at"].is_string(), "{body}");
    assert_eq!(body["items"][0]["end_date"], Value::Null);
    assert_eq!(body["items"][0]["end_at"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calendar_example_returns_kind_and_real_end() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let app = support::app(&db.pool);

    let mut all_day_task = support::new_item(household.tasks_list_id, "Вседневная");
    all_day_task.due_date = Some(date(2026, 11, 10));
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        all_day_task,
    )
    .await;

    let mut timed_event = support::new_item(household.events_list_id, "Маникюр");
    timed_event.due_at = Some(utc(2026, 11, 11, 11, 0));
    timed_event.end_at = Some(utc(2026, 11, 11, 12, 30));
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        timed_event,
    )
    .await;

    let mut multi_day_event = support::new_item(household.events_list_id, "Отпуск");
    multi_day_event.due_date = Some(date(2027, 3, 5));
    multi_day_event.end_date = Some(date(2027, 3, 10));
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        multi_day_event,
    )
    .await;

    let (status, body) = support::request(
        &app,
        Method::GET,
        "/api/v1/calendar?start=2026-11-01&end=2027-04-01",
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let events = body["events"].as_array().expect("events array");
    assert_eq!(
        events
            .iter()
            .map(|event| event["title"].as_str().unwrap_or_default())
            .collect::<Vec<_>>(),
        vec!["Вседневная", "Маникюр", "Отпуск"],
        "the example is ordered by start"
    );
    let by_title = |title: &str| {
        events
            .iter()
            .find(|event| event["title"] == title)
            .unwrap_or_else(|| panic!("{title} is missing: {body}"))
    };

    let task = by_title("Вседневная");
    assert_eq!(task["kind"], "tasks");
    assert_eq!(task["start"], "2026-11-10");
    assert_eq!(task["end"], "2026-11-11");
    assert_eq!(task.get("assignee_user_id"), Some(&Value::Null));

    let event = by_title("Маникюр");
    assert_eq!(event["kind"], "events");
    assert_eq!(event["start"], "2026-11-11T11:00:00Z");
    assert_eq!(event["end"], "2026-11-11T12:30:00Z");
    assert_eq!(event["all_day"], false);
    assert_eq!(event.get("assignee_user_id"), Some(&Value::Null));

    let multi_day = by_title("Отпуск");
    assert_eq!(multi_day["kind"], "events");
    assert_eq!(multi_day["start"], "2027-03-05");
    assert_eq!(
        multi_day["end"], "2027-03-11",
        "the inclusive end date is returned exclusive"
    );
    assert_eq!(multi_day["all_day"], true);
    assert_eq!(multi_day.get("assignee_user_id"), Some(&Value::Null));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calendar_recurring_event_example_keeps_its_duration() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let app = support::app(&db.pool);

    let mut input = support::new_item(household.events_list_id, "Тренировка");
    input.due_at = Some(utc(2026, 11, 3, 15, 0));
    input.end_at = Some(utc(2026, 11, 3, 16, 0));
    input.recurrence = Some(support::recurrence(RecurrenceFreq::Weekly, vec![2]));
    support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    let (status, body) = support::request(
        &app,
        Method::GET,
        "/api/v1/calendar?start=2026-11-01&end=2026-12-01",
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let occurrence = body["events"]
        .as_array()
        .expect("events array")
        .iter()
        .find(|event| event["title"] == "Тренировка")
        .expect("recurring event");
    assert_eq!(occurrence["kind"], "events");
    assert_eq!(occurrence["start"], "2026-11-03T15:00:00Z");
    assert_eq!(occurrence["end"], "2026-11-03T16:00:00Z");
    assert_eq!(
        body["events"]
            .as_array()
            .expect("events array")
            .iter()
            .filter(|event| event["title"] == "Тренировка")
            .count(),
        4
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_exposes_the_event_kind_and_end() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let app = support::app(&db.pool);
    let timezone = tasklerq::domain::recurrence::parse_timezone("Europe/Moscow").expect("timezone");

    let due = (Utc::now() + chrono::Duration::days(1))
        .with_nanosecond(0)
        .expect("truncate to seconds");
    let end = due + chrono::Duration::minutes(90);
    let mut input = support::new_item(household.events_list_id, "Снапшот-событие");
    input.due_at = Some(due);
    input.end_at = Some(end);
    input.assignee_user_id = Some(household.owner_id);
    let event = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        input,
    )
    .await;

    // §5.4: многодневное событие, начавшееся до сегодня, попадает в снапшот
    // со своими началом и концом, хотя окно начинается с сегодняшнего дня.
    let today = Utc::now().with_timezone(&timezone).date_naive();
    let started = today - chrono::Duration::days(1);
    let last_day = today + chrono::Duration::days(1);
    let mut multi_day = support::new_item(household.events_list_id, "Многодневное");
    multi_day.due_date = Some(started);
    multi_day.end_date = Some(last_day);
    let multi_day = support::create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        multi_day,
    )
    .await;

    let calendar_end = (Utc::now() + chrono::Duration::days(7))
        .format("%Y-%m-%d")
        .to_string();
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/snapshot?calendar_end={calendar_end}"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let by_id = |id: &str| {
        body["calendar_events"]
            .as_array()
            .expect("calendar events")
            .iter()
            .find(|occurrence| occurrence["item_id"] == id)
            .unwrap_or_else(|| panic!("event {id} is missing from the snapshot: {body}"))
    };
    let occurrence = by_id(&event.id.to_string());
    assert_eq!(occurrence["kind"], "events");
    assert_eq!(
        occurrence["end"],
        end.format("%Y-%m-%dT%H:%M:%SZ").to_string()
    );
    assert_eq!(
        occurrence["assignee_user_id"],
        household.owner_id.to_string()
    );

    let multi_day = by_id(&multi_day.id.to_string());
    assert_eq!(multi_day["kind"], "events");
    assert_eq!(multi_day["start"], started.to_string());
    assert_eq!(
        multi_day["end"],
        (last_day + chrono::Duration::days(1)).to_string(),
        "the inclusive end date is returned exclusive"
    );
    assert_eq!(multi_day["all_day"], true);
    assert_eq!(multi_day.get("assignee_user_id"), Some(&Value::Null));
}
