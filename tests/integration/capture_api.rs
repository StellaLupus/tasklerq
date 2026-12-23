//! Contract-тесты внешнего `POST /api/v1/capture`.

use crate::support;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tasklerq::capture::draft;
use tasklerq::capture::prompt::PROMPT_VERSION;
use tasklerq::config::CaptureConfig;
use tasklerq::http::api::capture::CaptureState;
use tasklerq::http::router::{AppState, build_router};
use tasklerq::llm::{Chain, LlmError, LlmHandle, LlmSnapshot};
use tasklerq::security_audit::Audit;
use tower::ServiceExt;
use uuid::Uuid;

use support::{db, issue_token};

/// Двойник слота: отдаёт заготовленные ответы по очереди.
type StubAi = support::llm::BackendDouble;

fn config() -> CaptureConfig {
    CaptureConfig {
        enabled: true,
        voice_timeout_ms: 8_000,
        voice_fallback_raw: false,
        rate_limit_per_min: 10,
        max_text_chars: 2_000,
    }
}

fn app(pool: &PgPool, ai: Arc<StubAi>, config: CaptureConfig) -> Router {
    app_with(pool, Some(ai), config, 200)
}

fn app_with(pool: &PgPool, ai: Option<Arc<StubAi>>, config: CaptureConfig, quota: u32) -> Router {
    let llm = ai.map(|backend| Arc::new(support::llm::chain(backend, None)));
    app_chain(pool, llm, config, quota)
}

fn app_chain(pool: &PgPool, llm: Option<Arc<Chain>>, config: CaptureConfig, quota: u32) -> Router {
    build_router(
        AppState::new(pool.clone(), Audit::new(pool.clone())).with_capture(CaptureState::new(
            config,
            LlmHandle::new(LlmSnapshot::for_tests_without_settings(llm, quota)),
        )),
    )
}

/// Один ответ LLM: валидная покупка.
fn shopping(title: &str) -> Value {
    support::llm::v4::response(vec![support::llm::v4::shopping(title)])
}

/// Ответ LLM: две валидные покупки.
fn two_purchases() -> Value {
    support::llm::v4::response(vec![
        support::llm::v4::shopping("молоко"),
        support::llm::v4::shopping("хлеб"),
    ])
}

fn body(text: &str, source: &str, mode: &str) -> Value {
    json!({"text": text, "source": source, "mode": mode})
}

async fn call(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let body = match body {
        Some(body) => {
            builder = builder.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&body).expect("json body"))
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).expect("request"))
        .await
        .expect("router should respond");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body should be readable")
        .to_bytes();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, json)
}

async fn raw(app: &Router, token: &str, payload: &str) -> (StatusCode, Value) {
    raw_with_content_type(app, token, Some("application/json"), payload).await
}

async fn raw_with_content_type(
    app: &Router,
    token: &str,
    content_type: Option<&str>,
    payload: &str,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/capture")
        .header("authorization", format!("Bearer {token}"));
    if let Some(content_type) = content_type {
        builder = builder.header("content-type", content_type);
    }
    let response = app
        .clone()
        .oneshot(
            builder
                .body(Body::from(payload.to_owned()))
                .expect("request"),
        )
        .await
        .expect("router should respond");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body should be readable")
        .to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn item_count(pool: &PgPool, household_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM items WHERE household_id = $1 AND deleted_at IS NULL")
        .bind(household_id)
        .fetch_one(pool)
        .await
        .expect("count items")
}

async fn draft_count(pool: &PgPool, household_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM capture_drafts WHERE household_id = $1")
        .bind(household_id)
        .fetch_one(pool)
        .await
        .expect("count drafts")
}

async fn created_event_count(pool: &PgPool, household_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM item_events
         WHERE household_id = $1 AND event_type = 'created'",
    )
    .bind(household_id)
    .fetch_one(pool)
    .await
    .expect("count created events")
}

fn assert_error_envelope(json: &Value, code: &str) {
    assert_eq!(json["error"]["code"], code);
    assert!(json["error"]["message"].is_string());
    assert!(json["error"]["details"].is_object());
    assert!(json["error"]["request_id"].is_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_without_a_token_is_rejected_before_the_llm() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        None,
        Some(body("купить молоко", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_envelope(&json, "unauthorized");
    assert_eq!(ai.calls(), 0);
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_without_capture_scope_is_forbidden_and_creates_nothing() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить молоко", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_error_envelope(&json, "forbidden");
    assert_eq!(ai.calls(), 0);
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_capture_token_cannot_read_lists() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(&app, Method::GET, "/api/v1/lists", Some(&token), None).await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_error_envelope(&json, "forbidden");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_in_a_query_parameter_is_not_accepted() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        &format!("/api/v1/capture?token={token}"),
        None,
        Some(body("купить молоко", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_envelope(&json, "unauthorized");
    assert_eq!(ai.calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_in_a_query_parameter_is_not_accepted_on_any_route() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(
        &db.pool,
        household.household_id,
        &["capture:write", "ha:read"],
    )
    .await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    for parameter in ["token", "access_token"] {
        let (status, _, json) = call(
            &app,
            Method::POST,
            &format!("/api/v1/capture?{parameter}={token}"),
            None,
            Some(body("купить молоко", "ha_voice", "auto")),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{parameter}: {json}");
        assert_error_envelope(&json, "unauthorized");

        let uris = [
            format!("/api/v1/lists?{parameter}={token}"),
            format!(
                "/api/v1/lists/{}/items?{parameter}={token}",
                household.tasks_list_id
            ),
            format!("/api/v1/search?q=молоко&{parameter}={token}"),
        ];
        for uri in uris {
            let (status, _, json) = call(&app, Method::GET, &uri, None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}: {json}");
            assert_error_envelope(&json, "unauthorized");
        }
    }

    assert_eq!(ai.calls(), 0);
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_query_token_is_not_accepted_on_capture_actions_and_writes() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(
        &db.pool,
        household.household_id,
        &["capture:write", "ha:write"],
    )
    .await;
    let ai = StubAi::new(vec![Ok(shopping("молоко"))]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = auto_capture(&app, &token).await;
    let item_id: Uuid =
        sqlx::query_scalar("SELECT id FROM items WHERE capture_id = $1 AND deleted_at IS NULL")
            .bind(capture_id)
            .fetch_one(&db.pool)
            .await
            .expect("capture item");
    let lists_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM lists WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_one(&db.pool)
            .await
            .expect("list count");

    for action in ["confirm", "cancel", "undo"] {
        let uri = format!("{}?access_token={token}", action_uri(capture_id, action));
        let (status, _, json) = call(&app, Method::POST, &uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{action}: {json}");
        assert_error_envelope(&json, "unauthorized");
    }

    let (status, _, json) = call(
        &app,
        Method::POST,
        &format!("/api/v1/captures/undo-last?token={token}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{json}");
    assert_error_envelope(&json, "unauthorized");

    let (status, _, json) = call(
        &app,
        Method::POST,
        &format!("/api/v1/lists?token={token}"),
        None,
        Some(json!({"kind": "checklist", "name": "Чужой список"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{json}");
    assert_error_envelope(&json, "unauthorized");

    let (status, _, json) = call(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}?access_token={token}"),
        None,
        Some(json!({"version": 1, "title": "изменено"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{json}");
    assert_error_envelope(&json, "unauthorized");

    let title: String = sqlx::query_scalar("SELECT title FROM items WHERE id = $1")
        .bind(item_id)
        .fetch_one(&db.pool)
        .await
        .expect("item title");
    assert_eq!(title, "молоко");
    assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 1);
    let lists_after: i64 = sqlx::query_scalar("SELECT count(*) FROM lists WHERE household_id = $1")
        .bind(household.household_id)
        .fetch_one(&db.pool)
        .await
        .expect("list count");
    assert_eq!(lists_after, lists_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_over_sixteen_kilobytes_is_rejected_without_parsing() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body(&"a".repeat(17_000), "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_error_envelope(&json, "payload_too_large");
    assert_eq!(ai.calls(), 0);
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_over_the_configured_limit_is_rejected_before_the_llm() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body(&"a".repeat(2_500), "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error_envelope(&json, "validation_error");
    assert_eq!(ai.calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exactly_the_text_limit_is_accepted_and_one_more_character_is_not() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(shopping("молоко"))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body(&"a".repeat(2_000), "ha_voice", "auto")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    assert_eq!(ai.calls(), 1);
    assert_eq!(item_count(&db.pool, household.household_id).await, 1);

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body(&"a".repeat(2_001), "ha_voice", "auto")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{json}");
    assert_error_envelope(&json, "validation_error");
    assert_eq!(ai.calls(), 1);
    assert_eq!(item_count(&db.pool, household.household_id).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_request_fields_are_rejected_before_the_llm() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    let cases = [
        body("   ", "ha_voice", "auto"),
        json!({"text": "купить молоко", "source": "telegram", "mode": "auto"}),
        json!({"text": "купить молоко", "source": "ha_voice", "mode": "later"}),
        json!({"text": "купить молоко", "source": "ha_voice", "mode": "auto", "hint": "books"}),
        json!({"text": "купить молоко", "source": "ha_voice", "mode": "auto",
               "list_id": foreign.tasks_list_id}),
        json!({"text": "купить молоко", "source": "ha_voice", "mode": "auto",
               "list_id": Uuid::now_v7()}),
        json!({"text": "купить молоко", "source": "ha_voice", "mode": "auto",
               "unknown_field": true}),
    ];

    for body in cases {
        let (status, _, json) = call(
            &app,
            Method::POST,
            "/api/v1/capture",
            Some(&token),
            Some(body.clone()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "body must be rejected: {body}"
        );
        assert_error_envelope(&json, "validation_error");
    }

    let (status, json) = raw(&app, &token, "{not json").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error_envelope(&json, "validation_error");
    assert_eq!(ai.calls(), 0);
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_explicit_events_list_creates_an_event() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::with(
            support::llm::v4::with(
                support::llm::v4::event("Маникюр"),
                "date",
                support::llm::v4::date_offset(1, "days"),
            ),
            "time",
            json!("14:00"),
        ),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({
            "text": "маникюр завтра с 14 до 15:30",
            "source": "api",
            "mode": "auto",
            "list_id": household.events_list_id,
            "idempotency_key": "events-list"
        })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    assert_eq!(json["fallback"], false);
    assert_eq!(json["items"][0]["kind"], "events");
    assert_eq!(
        json["items"][0]["list_id"],
        household.events_list_id.to_string()
    );
    assert_eq!(json["items"][0]["title"], "Маникюр");
    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.contains("событие"), "{speech}");
    assert!(!speech.contains("элемент"), "{speech}");

    let (list_id, due_at): (Uuid, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT list_id, due_at FROM items WHERE id = $1")
            .bind(Uuid::parse_str(json["items"][0]["id"].as_str().expect("id")).expect("uuid"))
            .fetch_one(&db.pool)
            .await
            .expect("item row");
    assert_eq!(
        list_id, household.events_list_id,
        "the event must be created in the requested events list"
    );
    assert!(due_at.is_some());
    assert_eq!(ai.calls(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interval_phrase_with_an_event_answer_creates_an_event() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::with(
            support::llm::v4::with(
                support::llm::v4::with(
                    support::llm::v4::event("Маникюр"),
                    "date",
                    support::llm::v4::date_offset(1, "days"),
                ),
                "time",
                json!("14:00"),
            ),
            "end_time",
            json!("15:30"),
        ),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("маникюр завтра с 14 до 15:30", "api", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    assert_eq!(json["items"][0]["kind"], "events");
    assert_eq!(
        json["items"][0]["list_id"],
        household.events_list_id.to_string(),
        "an unnamed list must use the default events list"
    );

    let today = Utc::now()
        .with_timezone(&chrono_tz::Europe::Moscow)
        .date_naive();
    let tomorrow = today.succ_opt().expect("tomorrow");
    let (due_at, end_at): (Option<DateTime<Utc>>, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT due_at, end_at FROM items WHERE id = $1")
            .bind(Uuid::parse_str(json["items"][0]["id"].as_str().expect("id")).expect("uuid"))
            .fetch_one(&db.pool)
            .await
            .expect("item row");
    assert_eq!(
        due_at,
        Some(
            tomorrow
                .and_hms_opt(14, 0, 0)
                .and_then(|local| {
                    chrono::TimeZone::from_local_datetime(&chrono_tz::Europe::Moscow, &local)
                        .single()
                })
                .expect("local start")
                .with_timezone(&Utc)
        )
    );
    assert_eq!(
        end_at,
        Some(
            tomorrow
                .and_hms_opt(15, 30, 0)
                .and_then(|local| {
                    chrono::TimeZone::from_local_datetime(&chrono_tz::Europe::Moscow, &local)
                        .single()
                })
                .expect("local end")
                .with_timezone(&Utc)
        )
    );
    assert_eq!(
        json["items"][0]["end_at"],
        end_at.map(|at| json!(at)).unwrap_or(Value::Null),
        "the response must carry the event end"
    );
    assert_eq!(json["speech"], "Добавил событие: Маникюр.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_multi_day_event_keeps_the_last_day() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::with(
            support::llm::v4::with(
                support::llm::v4::event("Отпуск"),
                "date",
                support::llm::v4::date(5, 3, 2027),
            ),
            "end",
            support::llm::v4::date(10, 3, 2027),
        ),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("отпуск с 5 по 10 марта", "api", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    assert_eq!(json["items"][0]["kind"], "events");
    assert_eq!(json["items"][0]["due_date"], "2027-03-05");
    assert_eq!(json["items"][0]["end_date"], "2027-03-10");

    let (due_date, end_date): (Option<NaiveDate>, Option<NaiveDate>) =
        sqlx::query_as("SELECT due_date, end_date FROM items WHERE id = $1")
            .bind(Uuid::parse_str(json["items"][0]["id"].as_str().expect("id")).expect("uuid"))
            .fetch_one(&db.pool)
            .await
            .expect("item row");
    assert_eq!(
        due_date,
        Some(NaiveDate::from_ymd_opt(2027, 3, 5).expect("date"))
    );
    assert_eq!(
        end_date,
        Some(NaiveDate::from_ymd_opt(2027, 3, 10).expect("date")),
        "the last day of an all-day event is inclusive"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_without_a_start_degrades_in_auto_to_one_fallback_item() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::event("Встреча с Петей"),
    ]))]);
    let mut config = config();
    config.voice_fallback_raw = true;
    let app = app(&db.pool, ai.clone(), config);
    let text = "встреча с Петей";

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body(text, "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    assert_eq!(json["fallback"], true);
    assert_eq!(json["items"].as_array().expect("items").len(), 1);
    assert_eq!(json["items"][0]["title"], text);
    assert_eq!(json["items"][0]["kind"], "tasks");
    assert_eq!(
        json["items"][0]["list_id"],
        household.tasks_list_id.to_string(),
        "the fallback item goes to the default task list"
    );
    let items: i64 =
        sqlx::query_scalar("SELECT count(*) FROM items WHERE household_id = $1 AND list_id = $2")
            .bind(household.household_id)
            .bind(household.events_list_id)
            .fetch_one(&db.pool)
            .await
            .expect("events");
    assert_eq!(items, 0, "the event must not be created");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_valid_task_with_an_event_without_a_start_degrades_the_whole_answer() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::with(
            support::llm::v4::task("позвонить маме"),
            "date",
            support::llm::v4::date_offset(1, "days"),
        ),
        support::llm::v4::event("Встреча с Петей"),
    ]))]);
    let mut config = config();
    config.voice_fallback_raw = true;
    let app = app(&db.pool, ai.clone(), config);

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("позвонить маме, встреча с Петей", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    assert_eq!(json["fallback"], true);
    assert_eq!(
        json["items"].as_array().expect("items").len(),
        1,
        "the whole answer degrades to one fallback item"
    );
    assert_eq!(json["items"][0]["kind"], "tasks");
    assert_eq!(item_count(&db.pool, household.household_id).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_events_list_receives_the_event() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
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
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::with(
            support::llm::v4::with(support::llm::v4::event("Собрание"), "list", json!("Школа")),
            "date",
            support::llm::v4::date_weekday("thursday", false),
        ),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("собрание в школе в четверг в 18:30", "api", "draft")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "draft");
    assert_eq!(json["items"][0]["kind"], "events");
    assert_eq!(json["items"][0]["list_id"], school.to_string());
    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.contains("событие"), "{speech}");
    assert!(!speech.contains("элемент"), "{speech}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interval_phrase_stays_a_task_and_never_becomes_an_event() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::task("маникюр"),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("маникюр завтра с 14 до 15:30", "ha_voice", "draft")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "draft");
    assert_eq!(json["items"][0]["kind"], "tasks");
    assert_eq!(
        json["items"][0]["list_id"],
        household.tasks_list_id.to_string()
    );
    assert_eq!(
        item_count(&db.pool, household.household_id).await,
        0,
        "a draft must not create an event"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_list_falls_back_to_the_kind_default() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::task("маникюр"),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("маникюр завтра", "api", "draft")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "draft");
    assert_eq!(json["items"][0]["kind"], "tasks");
    assert_eq!(
        json["items"][0]["list_id"],
        household.tasks_list_id.to_string(),
        "an empty list must use the default list of the kind"
    );

    let capture_id =
        Uuid::parse_str(json["capture_id"].as_str().expect("capture_id")).expect("uuid");
    let mut conn = db.pool.acquire().await.expect("connection");
    let view = draft::view(&mut conn, household.household_id, capture_id, Utc::now())
        .await
        .expect("view");
    assert_eq!(view.validated.items.len(), 1);
    assert!(
        !view.validated.items[0].list_auto_selected,
        "an empty list must not be marked as auto-selected"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_list_name_behaves_like_an_empty_list() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;

    let unnamed = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::shopping("молоко"),
    ]))]);
    let unnamed_app = app(&db.pool, unnamed, config());
    let (status, _, json) = call(
        &unnamed_app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить молоко", "api", "draft")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let unnamed_id = Uuid::parse_str(json["capture_id"].as_str().expect("id")).expect("uuid");

    let named = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::with(
            support::llm::v4::shopping("молоко"),
            "list",
            json!("Покупки"),
        ),
    ]))]);
    let named_app = app(&db.pool, named, config());
    let (status, _, json) = call(
        &named_app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить молоко", "api", "draft")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let named_id = Uuid::parse_str(json["capture_id"].as_str().expect("id")).expect("uuid");

    let mut conn = db.pool.acquire().await.expect("connection");
    let unnamed = draft::view(&mut conn, household.household_id, unnamed_id, Utc::now())
        .await
        .expect("unnamed view");
    let named = draft::view(&mut conn, household.household_id, named_id, Utc::now())
        .await
        .expect("named view");
    let (unnamed, named) = (&unnamed.validated.items[0], &named.validated.items[0]);
    assert_eq!(named.list_id, unnamed.list_id);
    assert_eq!(named.list_auto_selected, unnamed.list_auto_selected);
    assert!(!named.list_auto_selected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_of_another_kind_is_a_schema_error() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::with(
            support::llm::v4::task("маникюр"),
            "list",
            json!("Календарь"),
        ),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("маникюр завтра", "api", "draft")),
    )
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
    assert_error_envelope(&json, "service_unavailable");
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
    assert_eq!(draft_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_without_printable_characters_is_rejected_before_the_llm() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("\u{7}\u{8}", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{json}");
    assert_error_envelope(&json, "validation_error");
    assert_eq!(ai.calls(), 0, "the LLM must not be called for empty text");
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM llm_runs WHERE household_id = $1")
        .bind(household.household_id)
        .fetch_one(&db.pool)
        .await
        .expect("llm runs");
    assert_eq!(runs, 0, "no LLM run must be recorded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_or_wrong_content_type_is_rejected_before_the_llm() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let payload = serde_json::to_string(&body("купить молоко", "ha_voice", "auto")).expect("json");

    for content_type in [None, Some("text/plain")] {
        let (status, json) = raw_with_content_type(&app, &token, content_type, &payload).await;

        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{json}");
        assert_error_envelope(&json, "unsupported_media_type");
    }
    assert_eq!(ai.calls(), 0);
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_eleventh_capture_in_a_minute_is_rate_limited_per_token() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let first = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let second = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let mut answers: Vec<Result<Value, LlmError>> =
        (0..11).map(|_| Ok(shopping("молоко"))).collect();
    answers.push(Ok(shopping("хлеб")));
    let ai = StubAi::new(answers);
    let app = app(&db.pool, ai.clone(), config());

    for _ in 0..10 {
        let (status, _, json) = call(
            &app,
            Method::POST,
            "/api/v1/capture",
            Some(&first),
            Some(body("молоко", "api", "auto")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
    }
    assert_eq!(ai.calls(), 10);

    let (status, headers, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&first),
        Some(body("молоко", "api", "auto")),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_error_envelope(&json, "rate_limited");
    assert!(
        headers.get("retry-after").is_some(),
        "Retry-After is required"
    );
    assert_eq!(ai.calls(), 10, "the LLM must not be called when limited");

    // У второго токена свой счётчик.
    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&second),
        Some(body("хлеб", "api", "auto")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(ai.calls(), 11);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_applies_two_purchases_and_returns_the_full_contract() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({"text": "купить молоко и хлеб", "source": "ha_voice",
                    "mode": "auto", "hint": "shopping",
                    "idempotency_key": "019-test"})),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    let capture_id = json["capture_id"].as_str().expect("capture_id");
    assert_eq!(json["status"], "applied");
    assert_eq!(json["fallback"], false);
    assert!(json["draft_id"].is_null());
    assert!(json["expires_at"].is_null());
    assert_eq!(json["clarifications"], json!([]));
    assert_eq!(json["items"].as_array().expect("items").len(), 2);

    for item in json["items"].as_array().expect("items") {
        for key in [
            "id", "title", "list_id", "kind", "due_date", "due_at", "end_date", "end_at",
        ] {
            assert!(item.get(key).is_some(), "missing {key}: {item}");
        }
        assert!(item["id"].is_string());
        assert_eq!(item["kind"], "shopping");
        assert!(item["due_date"].is_null());
        assert!(item["due_at"].is_null());
    }
    assert_eq!(json["items"][0]["title"], "молоко");
    assert_eq!(json["items"][1]["title"], "хлеб");

    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.chars().count() <= 200, "{speech}");
    assert!(!speech.contains('\n'));
    for markdown in ['*', '#', '`', '[', ']'] {
        assert!(!speech.contains(markdown), "speech must be plain: {speech}");
    }

    let linked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items
         WHERE household_id = $1 AND capture_id = $2 AND source = 'ha_voice'
           AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .bind(Uuid::parse_str(capture_id).expect("uuid"))
    .fetch_one(&db.pool)
    .await
    .expect("count linked items");
    assert_eq!(linked, 2);

    let leaked_into_outbox: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outbox WHERE payload::text LIKE '%' || $1 || '%'")
            .bind(capture_id)
            .fetch_one(&db.pool)
            .await
            .expect("count outbox rows");
    assert_eq!(leaked_into_outbox, 0, "capture must not write to outbox");

    let (draft_status, draft_mode, applied_at, parser_version): (
        String,
        String,
        Option<DateTime<Utc>>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT status::text, mode::text, applied_at, prompt_version FROM capture_drafts
         WHERE id = $1 AND household_id = $2",
    )
    .bind(Uuid::parse_str(capture_id).expect("uuid"))
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("capture row");
    assert_eq!(draft_status, "applied");
    assert_eq!(draft_mode, "auto");
    assert!(applied_at.is_some(), "applied capture must have applied_at");
    assert_eq!(parser_version.as_deref(), Some(PROMPT_VERSION));

    assert_eq!(
        created_event_count(&db.pool, household.household_id).await,
        2,
        "each created item must have one created event"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_response_contains_only_the_items_created_by_this_capture() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let existing = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &household.owner(),
        support::new_item(household.shopping_list_id, "старое молоко"),
    )
    .await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({"text": "купить молоко и хлеб", "source": "ha_voice",
                    "mode": "auto", "hint": "shopping"})),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    let items = json["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    let ids: Vec<&str> = items
        .iter()
        .map(|item| item["id"].as_str().expect("item id"))
        .collect();
    let existing_id = existing.id.to_string();
    assert!(!ids.contains(&existing_id.as_str()));
    assert_eq!(items[0]["title"], "молоко");
    assert_eq!(items[1]["title"], "хлеб");
    assert_eq!(item_count(&db.pool, household.household_id).await, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_rejects_the_whole_capture_when_one_item_is_invalid() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::shopping("молоко"),
        support::llm::v4::with(
            support::llm::v4::shopping("хлеб"),
            "date",
            support::llm::v4::date(1, 1, 2000),
        ),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить молоко и хлеб", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "rejected");
    assert_eq!(json["fallback"], false);
    assert_eq!(json["items"], json!([]));
    assert!(json["capture_id"].is_string());
    assert!(json["draft_id"].is_null());
    assert!(json["expires_at"].is_null());
    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.starts_with("Не смог добавить:"), "{speech}");
    assert!(speech.contains("дата уже прошла"), "{speech}");
    assert!(!speech.contains("date_past"), "{speech}");
    assert!(speech.chars().count() <= 200);

    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
    assert_eq!(draft_count(&db.pool, household.household_id).await, 0);
    assert_eq!(
        created_event_count(&db.pool, household.household_id).await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_rolls_back_items_events_and_the_capture_row_on_a_midway_failure() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;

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

    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::shopping("молоко"),
        support::llm::v4::shopping(&marker),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить молоко и хлеб", "ha_voice", "auto")),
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

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_error_envelope(&json, "internal_error");
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
    assert_eq!(
        created_event_count(&db.pool, household.household_id).await,
        0
    );
    assert_eq!(draft_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_creates_an_item_without_an_assignee() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::task("позвонить маме"),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("позвонить маме", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    assert_eq!(json["items"].as_array().expect("items").len(), 1);
    let capture_id =
        Uuid::parse_str(json["capture_id"].as_str().expect("capture_id")).expect("uuid");
    let assignee: Option<Uuid> =
        sqlx::query_scalar("SELECT assignee_user_id FROM items WHERE capture_id = $1")
            .bind(capture_id)
            .fetch_one(&db.pool)
            .await
            .expect("item assignee");
    assert!(assignee.is_none(), "an empty assignee must stay empty");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_creates_an_item_without_an_assignee_when_the_name_is_ambiguous() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    sqlx::query("UPDATE users SET display_name = 'Алексей' WHERE household_id = $1")
        .bind(household.household_id)
        .execute(&db.pool)
        .await
        .expect("same-named members");
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::with(
            support::llm::v4::task("позвонить маме"),
            "assignee",
            json!("Алексей"),
        ),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("позвонить маме", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    let capture_id =
        Uuid::parse_str(json["capture_id"].as_str().expect("capture_id")).expect("uuid");
    let assignee: Option<Uuid> =
        sqlx::query_scalar("SELECT assignee_user_id FROM items WHERE capture_id = $1")
            .bind(capture_id)
            .fetch_one(&db.pool)
            .await
            .expect("item assignee");
    assert!(assignee.is_none(), "ambiguous assignee must be dropped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft_mode_keeps_the_strict_assignee_check() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    sqlx::query("UPDATE users SET display_name = 'Алексей' WHERE household_id = $1")
        .bind(household.household_id)
        .execute(&db.pool)
        .await
        .expect("same-named members");
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::with(
            support::llm::v4::task("позвонить маме"),
            "assignee",
            json!("Алексей"),
        ),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("позвонить маме", "api", "draft")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "draft");
    assert!(json["items"][0]["id"].is_null());
    let capture_id =
        Uuid::parse_str(json["capture_id"].as_str().expect("capture_id")).expect("uuid");
    let mut conn = db.pool.acquire().await.expect("connection");
    let view = draft::view(&mut conn, household.household_id, capture_id, Utc::now())
        .await
        .expect("draft view");
    assert_eq!(view.validated.items[0].errors[0].code, "assignee_ambiguous");
    assert!(!view.validated.is_valid());
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_drops_empty_optionals_and_returns_clarifications_without_blocking() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response_with(
        vec![support::llm::v4::with(
            support::llm::v4::shopping("молоко"),
            "notes",
            json!("   "),
        )],
        json!([{"item": 0, "topic": "list"}]),
    ))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить молоко", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    assert_eq!(json["clarifications"], json!(["В какой список?"]));
    assert_eq!(json["items"].as_array().expect("items").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_list_name_is_a_schema_error() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::with(
            support::llm::v4::task("позвонить маме"),
            "list",
            json!("Несуществующий список"),
        ),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("позвонить маме", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
    assert_error_envelope(&json, "service_unavailable");
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_five_item_capture_speaks_only_the_count() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let items: Vec<Value> = ["молоко", "хлеб", "сыр", "яйца", "масло"]
        .into_iter()
        .map(support::llm::v4::shopping)
        .collect();
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(items))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить пять продуктов", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.contains('5'), "{speech}");
    for title in ["молоко", "хлеб", "сыр", "яйца", "масло"] {
        assert!(!speech.contains(title), "{speech}");
    }
    assert!(speech.chars().count() <= 200, "{speech}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn too_many_items_is_a_rejected_input_and_does_not_open_the_breaker() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let items: Vec<Value> = (0..21)
        .map(|n| support::llm::v4::task(&format!("задача {n}")))
        .collect();
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(items))]);
    let chain = Arc::new(support::llm::chain(ai.clone(), None));
    // Один сбой до порога: если ошибка ввода считалась бы сбоем LLM,
    // предохранитель разомкнулся бы этим вызовом.
    for _ in 0..4 {
        chain.primary().breaker().record_failure(Utc::now());
    }
    let app = app_chain(&db.pool, Some(chain.clone()), config(), 200);

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("двадцать одна задача", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "rejected");
    assert_eq!(json["fallback"], false);
    assert_eq!(json["items"], json!([]));
    assert!(json["capture_id"].is_string());
    assert!(json["draft_id"].is_null());
    assert!(json["expires_at"].is_null());
    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.chars().count() <= 200, "{speech}");
    assert!(speech.contains("Слишком много"), "{speech}");
    assert!(!speech.contains("too_many_items"), "{speech}");

    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
    assert_eq!(draft_count(&db.pool, household.household_id).await, 0);
    assert!(
        chain.primary().breaker().allow(Utc::now()),
        "an input error must not open the breaker"
    );

    let (run_status, error_code): (String, Option<String>) =
        sqlx::query_as("SELECT status::text, error_code FROM llm_runs WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_one(&db.pool)
            .await
            .expect("llm run row");
    assert_eq!(run_status, "failure");
    assert_eq!(error_code.as_deref(), Some("too_many_items"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft_saves_a_pending_capture_and_creates_no_items() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let started = Utc::now();

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить молоко и хлеб", "api", "draft")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "draft");
    assert_eq!(json["fallback"], false);
    assert_eq!(json["items"].as_array().expect("items").len(), 2);
    for item in json["items"].as_array().expect("items") {
        assert!(item["id"].is_null(), "draft items have no id yet: {item}");
        assert_eq!(item["kind"], "shopping");
    }

    let capture_id = json["capture_id"].as_str().expect("capture_id");
    assert_eq!(json["draft_id"], capture_id);

    let expires_at = json["expires_at"]
        .as_str()
        .expect("expires_at")
        .parse::<DateTime<Utc>>()
        .expect("expires_at is RFC 3339");
    let lifetime = expires_at - started;
    assert!(
        lifetime >= Duration::minutes(14) && lifetime <= Duration::minutes(16),
        "draft lifetime is {lifetime}"
    );

    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
    let (status, source, mode): (String, String, String) = sqlx::query_as(
        "SELECT status::text, source::text, mode::text FROM capture_drafts
         WHERE id = $1 AND household_id = $2",
    )
    .bind(Uuid::parse_str(capture_id).expect("uuid"))
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("draft row");
    assert_eq!(status, "pending");
    assert_eq!(source, "api");
    assert_eq!(mode, "draft");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_llm_failure_returns_service_unavailable_without_leaking_text() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Err(LlmError::EmptyResponse)]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("секретная заметка про подарок", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_envelope(&json, "service_unavailable");
    let rendered = json.to_string();
    assert!(!rendered.contains("секретная"), "{rendered}");
    assert!(!rendered.contains("подарок"), "{rendered}");
    assert_eq!(ai.calls(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disabled_capture_route_looks_missing() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let mut disabled = config();
    disabled.enabled = false;
    let app = app(&db.pool, ai.clone(), disabled);

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить молоко", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error_envelope(&json, "not_found");
    assert_eq!(ai.calls(), 0);
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft_keeps_invalid_items_for_later_correction() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::shopping("молоко"),
        support::llm::v4::with(
            support::llm::v4::shopping("хлеб"),
            "date",
            support::llm::v4::date(1, 1, 2000),
        ),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить молоко и хлеб", "api", "draft")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "draft");
    assert_eq!(json["items"].as_array().expect("items").len(), 2);
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
    assert_eq!(draft_count(&db.pool, household.household_id).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_applied_speech_is_still_cut_to_two_hundred_characters() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let long = "очень длинное название покупки ".repeat(5);
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::shopping(&format!("{long}1")),
        support::llm::v4::shopping(&format!("{long}2")),
        support::llm::v4::shopping(&format!("{long}3")),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить три вещи", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.chars().count() <= 200, "{}", speech.chars().count());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_id_targets_the_exact_list() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let second: Uuid = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO lists (id, household_id, kind, name, is_default, position, created_at, updated_at)
         VALUES ($1, $2, 'shopping', 'Аптека', false, 10, now(), now())",
    )
    .bind(second)
    .bind(household.household_id)
    .execute(&db.pool)
    .await
    .expect("second list");
    let ai = StubAi::new(vec![Ok(shopping("молоко"))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({"text": "молоко", "source": "api", "mode": "auto",
                    "list_id": second})),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    assert_eq!(json["items"][0]["list_id"], second.to_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hint_uses_the_real_default_list_of_the_kind() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    // «Аптека» стоит первой, но списком по умолчанию остаются «Покупки».
    sqlx::query("UPDATE lists SET is_default = true WHERE id = $1")
        .bind(household.shopping_list_id)
        .execute(&db.pool)
        .await
        .expect("default shopping list");
    sqlx::query(
        "INSERT INTO lists (id, household_id, kind, name, is_default, position, created_at, updated_at)
         VALUES ($1, $2, 'shopping', 'Аптека', false, -1, now(), now())",
    )
    .bind(Uuid::now_v7())
    .bind(household.household_id)
    .execute(&db.pool)
    .await
    .expect("pharmacy list");

    let ai = StubAi::new(vec![Ok(shopping("молоко")), Ok(shopping("хлеб"))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({"text": "купить молоко", "source": "ha_voice",
                    "mode": "auto", "hint": "shopping"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(
        json["items"][0]["list_id"],
        household.shopping_list_id.to_string()
    );
    let capture_id =
        Uuid::parse_str(json["capture_id"].as_str().expect("capture_id")).expect("uuid");
    let stored_list: Uuid = sqlx::query_scalar("SELECT list_id FROM items WHERE capture_id = $1")
        .bind(capture_id)
        .fetch_one(&db.pool)
        .await
        .expect("item list");
    assert_eq!(stored_list, household.shopping_list_id);

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({"text": "купить хлеб", "source": "api",
                    "mode": "draft", "hint": "shopping"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "draft");
    assert_eq!(
        json["items"][0]["list_id"],
        household.shopping_list_id.to_string()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hint_sets_the_type_of_every_item() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    // Модель ошиблась с типом: подсказка вызывающей стороны сильнее.
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::task("позвонить маме"),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({"text": "позвонить маме", "source": "ha_voice",
                    "mode": "auto", "hint": "shopping"})),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    assert_eq!(json["items"][0]["kind"], "shopping");
    assert_eq!(
        json["items"][0]["list_id"],
        household.shopping_list_id.to_string()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_scope_is_checked_before_the_body_is_parsed() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, json) = raw(&app, &token, "{not json").await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_error_envelope(&json, "forbidden");
    assert_eq!(ai.calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_exhaustion_and_an_open_breaker_return_503_without_calling_the_llm() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;

    let quota_ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app_with(&db.pool, Some(quota_ai.clone()), config(), 0);
    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить молоко", "ha_voice", "auto")),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_envelope(&json, "service_unavailable");
    assert_eq!(quota_ai.calls(), 0);

    let breaker_ai = StubAi::new(vec![Ok(two_purchases())]);
    let chain = support::llm::chain(breaker_ai.clone(), None);
    support::llm::open_primary(&chain, Utc::now());
    let app = app_chain(&db.pool, Some(Arc::new(chain)), config(), 200);
    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить молоко", "ha_voice", "auto")),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_envelope(&json, "service_unavailable");
    assert_eq!(breaker_ai.calls(), 0);
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_llm_client_returns_503() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let app = app_with(&db.pool, None, config(), 200);

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить молоко", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error_envelope(&json, "service_unavailable");
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_capture_token_cannot_read_items() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::GET,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_error_envelope(&json, "forbidden");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_characters_are_removed_from_the_stored_capture_text_and_items() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(json!({
        "items": [support::llm::v4::shopping("молоко\u{7}")]
    }))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить\u{0} молоко\u{1}", "ha_voice", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["items"][0]["title"], "молоко");
    let capture_id =
        Uuid::parse_str(json["capture_id"].as_str().expect("capture id")).expect("uuid");
    let raw_text: String = sqlx::query_scalar("SELECT raw_text FROM capture_drafts WHERE id = $1")
        .bind(capture_id)
        .fetch_one(&db.pool)
        .await
        .expect("stored text");
    assert_eq!(raw_text, "купить молоко");
    let title: String = sqlx::query_scalar(
        "SELECT title FROM items WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("stored item");
    assert_eq!(title, "молоко");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shortcut_capture_creates_items_with_the_api_source() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(shopping("молоко"))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("молоко", "shortcut", "auto")),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    let capture_id =
        Uuid::parse_str(json["capture_id"].as_str().expect("capture_id")).expect("uuid");
    let source: String = sqlx::query_scalar(
        "SELECT source::text FROM items WHERE household_id = $1 AND capture_id = $2",
    )
    .bind(household.household_id)
    .bind(capture_id)
    .fetch_one(&db.pool)
    .await
    .expect("item source");
    assert_eq!(source, "api");
}

/// Создать внешний черновик из двух покупок и вернуть его `capture_id`.
async fn draft_capture(app: &Router, token: &str) -> Uuid {
    let (status, _, json) = call(
        app,
        Method::POST,
        "/api/v1/capture",
        Some(token),
        Some(body("купить молоко и хлеб", "api", "draft")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "draft");
    Uuid::parse_str(json["capture_id"].as_str().expect("capture_id")).expect("uuid")
}

/// Создать внешний `auto`-capture из двух покупок и вернуть его `capture_id`.
async fn auto_capture(app: &Router, token: &str) -> Uuid {
    let (status, _, json) = call(
        app,
        Method::POST,
        "/api/v1/capture",
        Some(token),
        Some(body("купить молоко и хлеб", "api", "auto")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    Uuid::parse_str(json["capture_id"].as_str().expect("capture_id")).expect("uuid")
}

fn action_uri(capture_id: Uuid, action: &str) -> String {
    format!("/api/v1/captures/{capture_id}/{action}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirm_applies_the_draft_and_repeats_idempotently() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = draft_capture(&app, &token).await;

    let (status, _, confirmed) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "confirm"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{confirmed}");
    assert_eq!(confirmed["capture_id"], capture_id.to_string());
    assert_eq!(confirmed["status"], "applied");
    assert_eq!(confirmed["fallback"], false);
    assert!(confirmed["draft_id"].is_null());
    assert!(confirmed["expires_at"].is_null());
    assert_eq!(confirmed["clarifications"], json!([]));
    let items = confirmed["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    for item in items {
        assert!(item["id"].is_string(), "{item}");
        assert_eq!(item["kind"], "shopping");
    }
    let speech = confirmed["speech"].as_str().expect("speech");
    assert!(speech.chars().count() <= 200, "{speech}");

    let linked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items
         WHERE household_id = $1 AND capture_id = $2 AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .bind(capture_id)
    .fetch_one(&db.pool)
    .await
    .expect("count linked items");
    assert_eq!(linked, 2);

    let first_ids: Vec<Value> = items.iter().map(|item| item["id"].clone()).collect();
    let (status, _, repeated) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "confirm"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{repeated}");
    let second_ids: Vec<Value> = repeated["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].clone())
        .collect();
    assert_eq!(first_ids, second_ids);
    assert_eq!(item_count(&db.pool, household.household_id).await, 2);

    // Применённый capture отменяется только через undo.
    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "cancel"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_error_envelope(&json, "conflict");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirming_an_expired_draft_returns_gone_and_creates_nothing() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = draft_capture(&app, &token).await;

    sqlx::query("UPDATE capture_drafts SET expires_at = now() - interval '1 minute' WHERE id = $1")
        .bind(capture_id)
        .execute(&db.pool)
        .await
        .expect("expire draft");

    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "confirm"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::GONE, "{json}");
    assert_error_envelope(&json, "gone");
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_is_repeatable_and_blocks_confirmation() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = draft_capture(&app, &token).await;

    let (status, _, cancelled) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "cancel"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["capture_id"], capture_id.to_string());
    assert_eq!(cancelled["status"], "cancelled");
    let speech = cancelled["speech"].as_str().expect("speech");
    assert!(speech.chars().count() <= 200, "{speech}");

    let (status, _, repeated) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "cancel"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{repeated}");
    assert_eq!(repeated["status"], "cancelled");

    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "confirm"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_error_envelope(&json, "conflict");
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirming_an_invalid_draft_returns_validation_error() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::shopping("молоко"),
        support::llm::v4::with(
            support::llm::v4::shopping("хлеб"),
            "date",
            support::llm::v4::date(1, 1, 2000),
        ),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = draft_capture(&app, &token).await;

    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "confirm"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{json}");
    assert_error_envelope(&json, "validation_error");
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_removes_only_the_items_of_its_own_capture() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases()), Ok(shopping("сыр"))]);
    let app = app(&db.pool, ai.clone(), config());
    let first = auto_capture(&app, &token).await;
    let second = auto_capture(&app, &token).await;

    let (status, _, undone) = call(
        &app,
        Method::POST,
        &action_uri(first, "undo"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{undone}");
    assert_eq!(undone["capture_id"], first.to_string());
    assert_eq!(undone["status"], "undone");
    assert_eq!(undone["removed"], 2);
    let speech = undone["speech"].as_str().expect("speech");
    assert!(speech.chars().count() <= 200, "{speech}");
    assert_eq!(item_count(&db.pool, household.household_id).await, 1);
    let remaining: Uuid = sqlx::query_scalar(
        "SELECT capture_id FROM items WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("remaining item");
    assert_eq!(remaining, second);

    let (status, _, repeated) = call(
        &app,
        Method::POST,
        &action_uri(first, "undo"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{repeated}");
    assert_eq!(repeated["status"], "undone");
    assert_eq!(repeated["removed"], 0);
    let speech = repeated["speech"].as_str().expect("speech");
    assert!(speech.chars().count() <= 200, "{speech}");
    assert_eq!(item_count(&db.pool, household.household_id).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_is_blocked_when_one_item_was_changed() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let write = issue_token(&db.pool, household.household_id, &["ha:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = auto_capture(&app, &token).await;

    let item_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM items WHERE household_id = $1 AND capture_id = $2 LIMIT 1",
    )
    .bind(household.household_id)
    .bind(capture_id)
    .fetch_one(&db.pool)
    .await
    .expect("item");
    let (status, _, json) = call(
        &app,
        Method::POST,
        &format!("/api/v1/items/{item_id}/complete"),
        Some(&write),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");

    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "undo"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_error_envelope(&json, "conflict");
    assert_eq!(item_count(&db.pool, household.household_id).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_is_closed_after_ten_minutes() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = auto_capture(&app, &token).await;

    sqlx::query(
        "UPDATE capture_drafts SET applied_at = now() - interval '11 minutes' WHERE id = $1",
    )
    .bind(capture_id)
    .execute(&db.pool)
    .await
    .expect("age capture");

    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "undo"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_error_envelope(&json, "conflict");
    assert_eq!(item_count(&db.pool, household.household_id).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_actions_hide_foreign_telegram_and_unknown_captures() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let stranger = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let stranger_token = issue_token(&db.pool, stranger.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = draft_capture(&app, &token).await;

    let telegram_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO capture_drafts (
             id, household_id, user_id, chat_id, source, mode, raw_text, parsed,
             status, fallback, created_at, expires_at
         )
         VALUES ($1, $2, $3, 1, 'telegram', 'draft', 'позвонить маме',
                 '{\"items\": [], \"clarifications\": []}'::jsonb,
                 'pending', false, now(), now() + interval '15 minutes')",
    )
    .bind(telegram_id)
    .bind(household.household_id)
    .bind(household.owner_id)
    .execute(&db.pool)
    .await
    .expect("telegram draft");

    for action in ["confirm", "cancel", "undo"] {
        let (status, _, json) = call(
            &app,
            Method::POST,
            &action_uri(capture_id, action),
            Some(&stranger_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{action}: {json}");
        assert_error_envelope(&json, "not_found");

        let (status, _, json) = call(
            &app,
            Method::POST,
            &action_uri(telegram_id, action),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{action}: {json}");
        assert_error_envelope(&json, "not_found");

        let (status, _, json) = call(
            &app,
            Method::POST,
            &action_uri(Uuid::now_v7(), action),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{action}: {json}");
        assert_error_envelope(&json, "not_found");
    }

    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

/// Создать `ha_voice auto` capture и вернуть его `capture_id`.
async fn voice_auto_capture(app: &Router, token: &str, text: &str) -> Uuid {
    let (status, _, json) = call(
        app,
        Method::POST,
        "/api/v1/capture",
        Some(token),
        Some(body(text, "ha_voice", "auto")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    Uuid::parse_str(json["capture_id"].as_str().expect("capture_id")).expect("uuid")
}

/// Создать `ha_voice draft` capture и вернуть его `capture_id`.
async fn voice_draft_capture(app: &Router, token: &str) -> Uuid {
    let (status, _, json) = call(
        app,
        Method::POST,
        "/api/v1/capture",
        Some(token),
        Some(body("купить молоко и хлеб", "ha_voice", "draft")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "draft");
    Uuid::parse_str(json["capture_id"].as_str().expect("capture_id")).expect("uuid")
}

async fn undo_last(app: &Router, token: &str) -> (StatusCode, Value) {
    let (status, _, json) = call(
        app,
        Method::POST,
        "/api/v1/captures/undo-last",
        Some(token),
        None,
    )
    .await;
    (status, json)
}

async fn live_items_in_capture(pool: &PgPool, capture_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM items
         WHERE capture_id = $1 AND deleted_at IS NULL",
    )
    .bind(capture_id)
    .fetch_one(pool)
    .await
    .expect("count live capture items")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_removes_only_the_latest_voice_capture() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases()), Ok(shopping("сыр"))]);
    let app = app(&db.pool, ai.clone(), config());
    let first = voice_auto_capture(&app, &token, "купить молоко и хлеб").await;
    let second = voice_auto_capture(&app, &token, "купить сыр").await;

    let (status, json) = undo_last(&app, &token).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["capture_id"], second.to_string());
    assert_eq!(json["status"], "undone");
    assert_eq!(json["removed"], 1);
    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.chars().count() <= 200, "{speech}");
    assert_eq!(live_items_in_capture(&db.pool, second).await, 0);
    assert_eq!(live_items_in_capture(&db.pool, first).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeating_undo_last_does_not_undo_an_earlier_capture() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases()), Ok(shopping("сыр"))]);
    let app = app(&db.pool, ai.clone(), config());
    let first = voice_auto_capture(&app, &token, "купить молоко и хлеб").await;
    let second = voice_auto_capture(&app, &token, "купить сыр").await;

    let (status, json) = undo_last(&app, &token).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["capture_id"], second.to_string());
    assert_eq!(json["removed"], 1);

    let (status, json) = undo_last(&app, &token).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["capture_id"], second.to_string());
    assert_eq!(json["removed"], 0);
    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.chars().count() <= 200, "{speech}");
    assert_eq!(live_items_in_capture(&db.pool, second).await, 0);
    assert_eq!(live_items_in_capture(&db.pool, first).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_ignores_a_voice_capture_older_than_ten_minutes() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = voice_auto_capture(&app, &token, "купить молоко и хлеб").await;
    sqlx::query(
        "UPDATE capture_drafts SET applied_at = now() - interval '11 minutes' WHERE id = $1",
    )
    .bind(capture_id)
    .execute(&db.pool)
    .await
    .expect("age capture");

    let (status, json) = undo_last(&app, &token).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(json["capture_id"].is_null(), "{json}");
    assert_eq!(json["status"], "undone");
    assert_eq!(json["removed"], 0);
    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.contains("Нечего"), "{speech}");
    assert!(speech.chars().count() <= 200, "{speech}");
    assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_chooses_an_earlier_voice_capture_over_later_other_sources() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![
        Ok(two_purchases()),
        Ok(shopping("сыр")),
        Ok(shopping("хлеб")),
    ]);
    let app = app(&db.pool, ai.clone(), config());
    let voice = voice_auto_capture(&app, &token, "купить молоко и хлеб").await;
    let api = auto_capture(&app, &token).await;
    let (status, _, automation) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить хлеб", "ha_automation", "auto")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{automation}");
    let automation =
        Uuid::parse_str(automation["capture_id"].as_str().expect("capture_id")).expect("uuid");

    // Более поздние capture других источников не должны перебивать голосовой.
    sqlx::query(
        "UPDATE capture_drafts
         SET applied_at = CASE id
             WHEN $1 THEN now() - interval '5 minutes'
             WHEN $2 THEN now() - interval '3 minutes'
             WHEN $3 THEN now() - interval '1 minute'
         END
         WHERE id = ANY($4)",
    )
    .bind(voice)
    .bind(api)
    .bind(automation)
    .bind(vec![voice, api, automation])
    .execute(&db.pool)
    .await
    .expect("set applied_at");

    let (status, json) = undo_last(&app, &token).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["capture_id"], voice.to_string());
    assert_eq!(json["removed"], 2);
    assert_eq!(live_items_in_capture(&db.pool, voice).await, 0);
    assert_eq!(live_items_in_capture(&db.pool, api).await, 1);
    assert_eq!(live_items_in_capture(&db.pool, automation).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_ignores_captures_of_other_sources() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases()), Ok(shopping("сыр"))]);
    let app = app(&db.pool, ai.clone(), config());
    let api = auto_capture(&app, &token).await;
    let (status, _, automation) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("купить сыр", "ha_automation", "auto")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{automation}");
    let automation =
        Uuid::parse_str(automation["capture_id"].as_str().expect("capture_id")).expect("uuid");

    let (status, json) = undo_last(&app, &token).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(json["capture_id"].is_null(), "{json}");
    assert_eq!(json["removed"], 0);
    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.chars().count() <= 200, "{speech}");
    assert_eq!(live_items_in_capture(&db.pool, api).await, 2);
    assert_eq!(live_items_in_capture(&db.pool, automation).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_undoes_a_confirmed_voice_draft() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = voice_draft_capture(&app, &token).await;
    let (status, _, confirmed) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "confirm"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");

    let (status, json) = undo_last(&app, &token).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["capture_id"], capture_id.to_string());
    assert_eq!(json["removed"], 2);
    assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_does_not_count_a_pending_voice_draft() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    voice_draft_capture(&app, &token).await;

    let (status, json) = undo_last(&app, &token).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(json["capture_id"].is_null(), "{json}");
    assert_eq!(json["removed"], 0);
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_undoes_a_voice_fallback_capture() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let mut config = config();
    config.voice_fallback_raw = true;
    let ai = StubAi::new(vec![Err(LlmError::Transport)]);
    let app = app(&db.pool, ai.clone(), config);
    let capture_id = voice_auto_capture(&app, &token, "купить молоко").await;

    let (status, json) = undo_last(&app, &token).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["capture_id"], capture_id.to_string());
    assert_eq!(json["removed"], 1);
    assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_is_blocked_when_an_item_was_completed() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let write = issue_token(&db.pool, household.household_id, &["ha:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = voice_auto_capture(&app, &token, "купить молоко и хлеб").await;
    let item_id: Uuid = sqlx::query_scalar("SELECT id FROM items WHERE capture_id = $1 LIMIT 1")
        .bind(capture_id)
        .fetch_one(&db.pool)
        .await
        .expect("item");
    let (status, _, json) = call(
        &app,
        Method::POST,
        &format!("/api/v1/items/{item_id}/complete"),
        Some(&write),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");

    let (status, json) = undo_last(&app, &token).await;

    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_error_envelope(&json, "conflict");
    assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_is_blocked_when_an_item_was_changed() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = voice_auto_capture(&app, &token, "купить молоко и хлеб").await;
    sqlx::query(
        "UPDATE items SET version = version + 1
         WHERE id = (SELECT id FROM items WHERE capture_id = $1 LIMIT 1)",
    )
    .bind(capture_id)
    .execute(&db.pool)
    .await
    .expect("change item");

    let (status, json) = undo_last(&app, &token).await;

    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_error_envelope(&json, "conflict");
    assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_ignores_another_households_voice_capture() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let stranger = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let stranger_token = issue_token(&db.pool, stranger.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = voice_auto_capture(&app, &token, "купить молоко и хлеб").await;

    let (status, json) = undo_last(&app, &stranger_token).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(json["capture_id"].is_null(), "{json}");
    assert_eq!(json["removed"], 0);
    assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_requires_the_scope_and_an_enabled_route() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let weak = issue_token(&db.pool, household.household_id, &["ha:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let enabled_app = app(&db.pool, ai.clone(), config());
    let capture_id = voice_auto_capture(&enabled_app, &token, "купить молоко и хлеб").await;

    let (status, _, json) = call(
        &enabled_app,
        Method::POST,
        "/api/v1/captures/undo-last",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{json}");
    assert_error_envelope(&json, "unauthorized");

    let (status, _, json) = call(
        &enabled_app,
        Method::POST,
        "/api/v1/captures/undo-last",
        Some(&weak),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{json}");
    assert_error_envelope(&json, "forbidden");

    let mut disabled = config();
    disabled.enabled = false;
    let disabled_app = app(&db.pool, ai.clone(), disabled);
    let (status, _, json) = call(
        &disabled_app,
        Method::POST,
        "/api/v1/captures/undo-last",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{json}");
    assert_error_envelope(&json, "not_found");
    assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirming_a_capture_after_undo_returns_conflict() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = auto_capture(&app, &token).await;

    let (status, _, undone) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "undo"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undone}");
    assert_eq!(undone["removed"], 2);

    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "confirm"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_error_envelope(&json, "conflict");
    let message = json["error"]["message"].as_str().expect("message");
    assert!(message.contains("undone"), "{message}");
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirming_a_fallback_capture_returns_its_fallback_flag() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let mut config = config();
    config.voice_fallback_raw = true;
    let ai = StubAi::new(vec![Err(LlmError::Transport)]);
    let app = app(&db.pool, ai.clone(), config);
    let capture_id = voice_auto_capture(&app, &token, "купить молоко").await;

    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "confirm"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["capture_id"], capture_id.to_string());
    assert_eq!(json["status"], "applied");
    assert_eq!(json["fallback"], true);
    assert_eq!(json["items"].as_array().expect("items").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaying_confirm_keeps_the_kind_of_a_soft_deleted_list() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let second: Uuid = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO lists (id, household_id, kind, name, is_default, position, created_at, updated_at)
         VALUES ($1, $2, 'shopping', 'Аптека', false, 10, now(), now())",
    )
    .bind(second)
    .bind(household.household_id)
    .execute(&db.pool)
    .await
    .expect("second list");
    let ai = StubAi::new(vec![Ok(shopping("молоко"))]);
    let app = app(&db.pool, ai.clone(), config());
    let (status, _, draft) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({"text": "молоко", "source": "api", "mode": "draft",
                    "list_id": second})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{draft}");
    let capture_id =
        Uuid::parse_str(draft["capture_id"].as_str().expect("capture_id")).expect("uuid");

    let (status, _, confirmed) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "confirm"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    assert_eq!(confirmed["items"][0]["kind"], "shopping");

    sqlx::query("UPDATE lists SET deleted_at = now() WHERE id = $1")
        .bind(second)
        .execute(&db.pool)
        .await
        .expect("delete list");

    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "confirm"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["items"].as_array().expect("items").len(), 1);
    assert!(json["items"][0]["id"].is_string(), "{json}");
    assert_eq!(json["items"][0]["kind"], "shopping");
    assert_eq!(json["items"][0]["list_id"], second.to_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_of_a_confirmed_draft_removes_its_items() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = draft_capture(&app, &token).await;
    let (status, _, confirmed) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "confirm"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    assert_eq!(item_count(&db.pool, household.household_id).await, 2);

    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "undo"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["removed"], 2);
    assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_of_pending_and_cancelled_drafts_returns_conflict() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = draft_capture(&app, &token).await;

    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "undo"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_error_envelope(&json, "conflict");

    let (status, _, cancelled) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "cancel"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");

    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "undo"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_error_envelope(&json, "conflict");
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_an_expired_draft_succeeds() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = draft_capture(&app, &token).await;
    sqlx::query("UPDATE capture_drafts SET expires_at = now() - interval '1 minute' WHERE id = $1")
        .bind(capture_id)
        .execute(&db.pool)
        .await
        .expect("expire draft");

    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "cancel"),
        Some(&token),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "cancelled");
    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.chars().count() <= 200, "{speech}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_actions_require_the_scope_and_an_enabled_route() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let weak = issue_token(&db.pool, household.household_id, &["ha:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let enabled_app = app(&db.pool, ai.clone(), config());
    let capture_id = draft_capture(&enabled_app, &token).await;

    for action in ["confirm", "cancel", "undo"] {
        let (status, _, json) = call(
            &enabled_app,
            Method::POST,
            &action_uri(capture_id, action),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{action}: {json}");
        assert_error_envelope(&json, "unauthorized");

        let (status, _, json) = call(
            &enabled_app,
            Method::POST,
            &action_uri(capture_id, action),
            Some(&weak),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{action}: {json}");
        assert_error_envelope(&json, "forbidden");
    }

    let mut disabled = config();
    disabled.enabled = false;
    let disabled_app = app(&db.pool, ai.clone(), disabled);
    for action in ["confirm", "cancel", "undo"] {
        let (status, _, json) = call(
            &disabled_app,
            Method::POST,
            &action_uri(capture_id, action),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{action}: {json}");
        assert_error_envelope(&json, "not_found");
    }

    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forbidden_capture_actions_leave_the_capture_and_its_items_untouched() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let weak = issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let ai = StubAi::new(vec![
        Ok(shopping("молоко")),
        Ok(shopping("хлеб")),
        Ok(shopping("сыр")),
    ]);
    let app = app(&db.pool, ai.clone(), config());

    let confirm_id = draft_capture(&app, &token).await;
    let (status, _, _) = call(
        &app,
        Method::POST,
        &action_uri(confirm_id, "confirm"),
        Some(&weak),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let status_text: String =
        sqlx::query_scalar("SELECT status::text FROM capture_drafts WHERE id = $1")
            .bind(confirm_id)
            .fetch_one(&db.pool)
            .await
            .expect("draft status");
    assert_eq!(status_text, "pending");
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);

    // Черновик остался рабочим: тот же confirm с нужным scope применяется.
    let (status, _, json) = call(
        &app,
        Method::POST,
        &action_uri(confirm_id, "confirm"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    assert_eq!(item_count(&db.pool, household.household_id).await, 1);

    let cancel_id = draft_capture(&app, &token).await;
    let (status, _, _) = call(
        &app,
        Method::POST,
        &action_uri(cancel_id, "cancel"),
        Some(&weak),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let status_text: String =
        sqlx::query_scalar("SELECT status::text FROM capture_drafts WHERE id = $1")
            .bind(cancel_id)
            .fetch_one(&db.pool)
            .await
            .expect("draft status");
    assert_eq!(status_text, "pending");

    let applied_id = auto_capture(&app, &token).await;
    let (status, _, _) = call(
        &app,
        Method::POST,
        &action_uri(applied_id, "undo"),
        Some(&weak),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(live_items_in_capture(&db.pool, applied_id).await, 1);
    assert_eq!(ai.calls(), 3, "forbidden actions must not call the LLM");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_uses_the_confirmation_time_not_the_draft_creation_time() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = voice_draft_capture(&app, &token).await;
    sqlx::query(
        "UPDATE capture_drafts SET created_at = now() - interval '11 minutes' WHERE id = $1",
    )
    .bind(capture_id)
    .execute(&db.pool)
    .await
    .expect("age draft creation");

    let (status, _, confirmed) = call(
        &app,
        Method::POST,
        &action_uri(capture_id, "confirm"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");

    let (status, json) = undo_last(&app, &token).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["capture_id"], capture_id.to_string());
    assert_eq!(json["removed"], 2);
    assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_reports_nothing_removed_when_the_items_are_already_deleted() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(two_purchases())]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = voice_auto_capture(&app, &token, "купить молоко и хлеб").await;
    sqlx::query("UPDATE items SET deleted_at = now() WHERE capture_id = $1")
        .bind(capture_id)
        .execute(&db.pool)
        .await
        .expect("delete items manually");

    let (status, json) = undo_last(&app, &token).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["capture_id"], capture_id.to_string());
    assert_eq!(json["removed"], 0);
    let speech = json["speech"].as_str().expect("speech");
    assert!(speech.contains("Отменять нечего"), "{speech}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn voice_auto_capture_with_author_resolves_self_attributes_records_and_suppresses_self_notification()
 {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let member_name: String = sqlx::query_scalar("SELECT display_name FROM users WHERE id = $1")
        .bind(household.member_id)
        .fetch_one(&db.pool)
        .await
        .expect("member display_name");
    let ai = StubAi::new(vec![Ok(support::llm::v4::response(vec![
        support::llm::v4::with(
            support::llm::v4::task("оплатить свет"),
            "assignee",
            json!(member_name),
        ),
    ]))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({
            "text": "добавь мне задачу оплатить свет",
            "source": "ha_voice",
            "mode": "auto",
            "author_user_id": household.member_id,
        })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "applied");
    let prompt_text: String = ai.requests()[0]
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        prompt_text.contains(&format!("- Автор заметки: \"{member_name}\"")),
        "capture-v4 prompt must include the author name: {prompt_text}"
    );
    let capture_id =
        Uuid::parse_str(json["capture_id"].as_str().expect("capture_id")).expect("capture uuid");
    let item_id =
        Uuid::parse_str(json["items"][0]["id"].as_str().expect("item id")).expect("item uuid");

    let (assignee_user_id, created_by_user_id): (Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("SELECT assignee_user_id, created_by_user_id FROM items WHERE id = $1")
            .bind(item_id)
            .fetch_one(&db.pool)
            .await
            .expect("item row");
    assert_eq!(assignee_user_id, Some(household.member_id));
    assert_eq!(created_by_user_id, Some(household.member_id));

    let draft_user_id: Option<Uuid> =
        sqlx::query_scalar("SELECT user_id FROM capture_drafts WHERE id = $1")
            .bind(capture_id)
            .fetch_one(&db.pool)
            .await
            .expect("draft row");
    assert_eq!(draft_user_id, Some(household.member_id));

    let (actor_type, actor_user_id): (String, Option<Uuid>) = sqlx::query_as(
        "SELECT actor_type::text, actor_user_id FROM item_events
         WHERE item_id = $1 AND event_type = 'created'",
    )
    .bind(item_id)
    .fetch_one(&db.pool)
    .await
    .expect("created event");
    assert_eq!(actor_type, "voice");
    assert_eq!(actor_user_id, Some(household.member_id));

    let run_user_id: Option<Uuid> =
        sqlx::query_scalar("SELECT user_id FROM llm_runs WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_one(&db.pool)
            .await
            .expect("llm run row");
    assert_eq!(run_user_id, Some(household.member_id));

    let notifications: i64 =
        sqlx::query_scalar("SELECT count(*) FROM notification_deliveries WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_one(&db.pool)
            .await
            .expect("notification deliveries count");
    assert_eq!(
        notifications, 0,
        "self-assignment must not create a notification"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft_capture_with_author_stores_draft_user_id() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(shopping("молоко"))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({
            "text": "купить молоко",
            "source": "ha_voice",
            "mode": "draft",
            "author_user_id": household.member_id,
        })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "draft");
    let draft_id =
        Uuid::parse_str(json["draft_id"].as_str().expect("draft_id")).expect("draft uuid");
    let draft_user_id: Option<Uuid> =
        sqlx::query_scalar("SELECT user_id FROM capture_drafts WHERE id = $1")
            .bind(draft_id)
            .fetch_one(&db.pool)
            .await
            .expect("draft row");
    assert_eq!(draft_user_id, Some(household.member_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_rejects_foreign_deleted_and_unknown_author_before_llm() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;

    sqlx::query("UPDATE users SET deleted_at = now() WHERE id = $1")
        .bind(household.member_id)
        .execute(&db.pool)
        .await
        .expect("soft-delete member");

    let ai = StubAi::new(vec![Ok(shopping("молоко"))]);
    let app = app(&db.pool, ai.clone(), config());

    for bad_author in [foreign.owner_id, household.member_id, Uuid::now_v7()] {
        let (status, _, json) = call(
            &app,
            Method::POST,
            "/api/v1/capture",
            Some(&token),
            Some(json!({
                "text": "купить молоко",
                "source": "ha_voice",
                "mode": "auto",
                "author_user_id": bad_author,
            })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "author={bad_author}: {json}"
        );
        assert_error_envelope(&json, "validation_error");
    }

    assert_eq!(ai.calls(), 0, "LLM must not be called for invalid author");
    assert_eq!(item_count(&db.pool, household.household_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn llm_validation_failure_with_author_records_actor_in_audit() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(json!({"unexpected": true}))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({
            "text": "купить молоко",
            "source": "ha_voice",
            "mode": "auto",
            "author_user_id": household.member_id,
        })),
    )
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");

    let (actor_type, actor_user_id): (String, Option<Uuid>) = sqlx::query_as(
        "SELECT actor_type::text, actor_user_id FROM audit_events
         WHERE household_id = $1 AND event_type = 'llm_validation_failed'
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("llm_validation_failed audit event");
    assert_eq!(actor_type, "voice");
    assert_eq!(actor_user_id, Some(household.member_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_auto_and_draft_expose_assignee_user_id_including_invalid_draft_items() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let member_name: String = sqlx::query_scalar("SELECT display_name FROM users WHERE id = $1")
        .bind(household.member_id)
        .fetch_one(&db.pool)
        .await
        .expect("member display_name");

    let ai = StubAi::new(vec![
        Ok(support::llm::v4::response(vec![
            support::llm::v4::with(
                support::llm::v4::task("оплатить свет"),
                "assignee",
                json!(member_name),
            ),
            support::llm::v4::task("вынести мусор"),
        ])),
        Ok(support::llm::v4::response(vec![
            support::llm::v4::with(
                support::llm::v4::task("позвонить врачу"),
                "assignee",
                json!(member_name),
            ),
            support::llm::v4::task("купить батарейки"),
        ])),
        Ok(support::llm::v4::response(vec![support::llm::v4::with(
            support::llm::v4::with(
                support::llm::v4::task("сдать отчёт"),
                "assignee",
                json!(member_name),
            ),
            "date",
            support::llm::v4::date(1, 1, 2000),
        )])),
    ]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, auto_json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("задачи", "ha_voice", "auto")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{auto_json}");
    assert_eq!(
        auto_json["items"][0]["assignee_user_id"],
        household.member_id.to_string()
    );
    assert!(
        auto_json["items"][1]
            .as_object()
            .expect("item object")
            .contains_key("assignee_user_id")
    );
    assert_eq!(auto_json["items"][1]["assignee_user_id"], Value::Null);

    let (status, _, draft_json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("задачи", "api", "draft")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{draft_json}");
    assert_eq!(
        draft_json["items"][0]["assignee_user_id"],
        household.member_id.to_string()
    );
    assert_eq!(draft_json["items"][1]["assignee_user_id"], Value::Null);

    let (status, _, invalid_draft_json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(body("сдать отчёт 1 января 2000", "api", "draft")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{invalid_draft_json}");
    assert_eq!(invalid_draft_json["status"], "draft");
    assert_eq!(
        invalid_draft_json["items"][0]["assignee_user_id"],
        household.member_id.to_string(),
        "draft item with another field error must still keep recognized assignee_user_id"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirm_undo_and_undo_last_inherit_draft_user_id() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(shopping("молоко")), Ok(shopping("хлеб"))]);
    let app = app(&db.pool, ai.clone(), config());

    // 1. Draft с author_user_id -> confirm -> undo
    let (status, _, draft_json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({
            "text": "купить молоко",
            "source": "ha_voice",
            "mode": "draft",
            "author_user_id": household.member_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{draft_json}");
    let draft_id =
        Uuid::parse_str(draft_json["capture_id"].as_str().expect("capture_id")).expect("uuid");

    let (status, _, confirmed) = call(
        &app,
        Method::POST,
        &action_uri(draft_id, "confirm"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    let item_id =
        Uuid::parse_str(confirmed["items"][0]["id"].as_str().expect("item id")).expect("uuid");

    let created_by: Option<Uuid> =
        sqlx::query_scalar("SELECT created_by_user_id FROM items WHERE id = $1")
            .bind(item_id)
            .fetch_one(&db.pool)
            .await
            .expect("created_by");
    assert_eq!(created_by, Some(household.member_id));

    let created_actor: Option<Uuid> = sqlx::query_scalar(
        "SELECT actor_user_id FROM item_events WHERE item_id = $1 AND event_type = 'created'",
    )
    .bind(item_id)
    .fetch_one(&db.pool)
    .await
    .expect("created actor");
    assert_eq!(created_actor, Some(household.member_id));

    let (status, _, undone) = call(
        &app,
        Method::POST,
        &action_uri(draft_id, "undo"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undone}");
    assert_eq!(undone["removed"], 1);

    let deleted_actor: Option<Uuid> = sqlx::query_scalar(
        "SELECT actor_user_id FROM item_events WHERE item_id = $1 AND event_type = 'deleted'",
    )
    .bind(item_id)
    .fetch_one(&db.pool)
    .await
    .expect("deleted actor");
    assert_eq!(deleted_actor, Some(household.member_id));

    // 2. Auto с author_user_id -> undo-last (без фильтра) наследует actor_user_id
    let (status, _, auto_json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({
            "text": "купить хлеб",
            "source": "ha_voice",
            "mode": "auto",
            "author_user_id": household.owner_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{auto_json}");
    let second_item_id =
        Uuid::parse_str(auto_json["items"][0]["id"].as_str().expect("item id")).expect("uuid");

    let (status, undo_last_json) = undo_last(&app, &token).await;
    assert_eq!(status, StatusCode::OK, "{undo_last_json}");
    assert_eq!(undo_last_json["removed"], 1);

    let undo_last_actor: Option<Uuid> = sqlx::query_scalar(
        "SELECT actor_user_id FROM item_events WHERE item_id = $1 AND event_type = 'deleted'",
    )
    .bind(second_item_id)
    .fetch_one(&db.pool)
    .await
    .expect("undo-last deleted actor");
    assert_eq!(undo_last_actor, Some(household.owner_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirm_undo_and_undo_last_fall_back_to_null_actor_when_author_is_deleted() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![
        Ok(shopping("молоко")),
        Ok(shopping("хлеб")),
        Ok(shopping("сыр")),
    ]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, draft_json) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({
            "text": "купить молоко",
            "source": "ha_voice",
            "mode": "draft",
            "author_user_id": household.member_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{draft_json}");
    let draft_id =
        Uuid::parse_str(draft_json["capture_id"].as_str().expect("capture_id")).expect("uuid");

    let (status, _, auto_for_undo) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({
            "text": "купить хлеб",
            "source": "ha_voice",
            "mode": "auto",
            "author_user_id": household.member_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{auto_for_undo}");
    let undo_capture_id =
        Uuid::parse_str(auto_for_undo["capture_id"].as_str().expect("capture_id")).expect("uuid");
    let undo_item_id =
        Uuid::parse_str(auto_for_undo["items"][0]["id"].as_str().expect("item id")).expect("uuid");

    let (status, _, auto_for_undo_last) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({
            "text": "купить сыр",
            "source": "ha_voice",
            "mode": "auto",
            "author_user_id": household.member_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{auto_for_undo_last}");
    let undo_last_item_id = Uuid::parse_str(
        auto_for_undo_last["items"][0]["id"]
            .as_str()
            .expect("item id"),
    )
    .expect("uuid");

    sqlx::query("UPDATE users SET deleted_at = now() WHERE id = $1")
        .bind(household.member_id)
        .execute(&db.pool)
        .await
        .expect("soft-delete member");

    // 1. undo-last (без фильтра) должен отменить последний auto с actor_user_id = NULL
    let (status, undo_last_json) = undo_last(&app, &token).await;
    assert_eq!(status, StatusCode::OK, "{undo_last_json}");
    assert_eq!(undo_last_json["removed"], 1);
    let undo_last_actor: Option<Uuid> = sqlx::query_scalar(
        "SELECT actor_user_id FROM item_events WHERE item_id = $1 AND event_type = 'deleted'",
    )
    .bind(undo_last_item_id)
    .fetch_one(&db.pool)
    .await
    .expect("undo-last actor");
    assert_eq!(undo_last_actor, None);

    // 2. undo по ID с удалённым автором проходит без 422, actor_user_id = NULL
    let (status, _, undo_json) = call(
        &app,
        Method::POST,
        &action_uri(undo_capture_id, "undo"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undo_json}");
    assert_eq!(undo_json["removed"], 1);
    let undo_actor: Option<Uuid> = sqlx::query_scalar(
        "SELECT actor_user_id FROM item_events WHERE item_id = $1 AND event_type = 'deleted'",
    )
    .bind(undo_item_id)
    .fetch_one(&db.pool)
    .await
    .expect("undo actor");
    assert_eq!(undo_actor, None);

    // 3. confirm черновика с удалённым автором проходит без 422, created_by/actor = NULL
    let (status, _, confirm_json) = call(
        &app,
        Method::POST,
        &action_uri(draft_id, "confirm"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{confirm_json}");
    let confirmed_item_id =
        Uuid::parse_str(confirm_json["items"][0]["id"].as_str().expect("item id")).expect("uuid");
    let created_by: Option<Uuid> =
        sqlx::query_scalar("SELECT created_by_user_id FROM items WHERE id = $1")
            .bind(confirmed_item_id)
            .fetch_one(&db.pool)
            .await
            .expect("created_by");
    assert_eq!(created_by, None);
    let created_actor: Option<Uuid> = sqlx::query_scalar(
        "SELECT actor_user_id FROM item_events WHERE item_id = $1 AND event_type = 'created'",
    )
    .bind(confirmed_item_id)
    .fetch_one(&db.pool)
    .await
    .expect("created actor");
    assert_eq!(created_actor, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_filters_by_author_user_id_and_leaves_newer_other_capture_intact() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(shopping("молоко")), Ok(shopping("хлеб"))]);
    let app = app(&db.pool, ai.clone(), config());

    let (status, _, capture_a) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({
            "text": "купить молоко",
            "source": "ha_voice",
            "mode": "auto",
            "author_user_id": household.owner_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{capture_a}");
    let capture_a_id =
        Uuid::parse_str(capture_a["capture_id"].as_str().expect("capture_id")).expect("uuid");
    let item_a_id =
        Uuid::parse_str(capture_a["items"][0]["id"].as_str().expect("item id")).expect("uuid");

    let (status, _, capture_b) = call(
        &app,
        Method::POST,
        "/api/v1/capture",
        Some(&token),
        Some(json!({
            "text": "купить хлеб",
            "source": "ha_voice",
            "mode": "auto",
            "author_user_id": household.member_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{capture_b}");
    let capture_b_id =
        Uuid::parse_str(capture_b["capture_id"].as_str().expect("capture_id")).expect("uuid");

    let (status, _, undo_a) = call(
        &app,
        Method::POST,
        "/api/v1/captures/undo-last",
        Some(&token),
        Some(json!({ "author_user_id": household.owner_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undo_a}");
    assert_eq!(undo_a["capture_id"], capture_a_id.to_string());
    assert_eq!(undo_a["removed"], 1);
    assert_eq!(live_items_in_capture(&db.pool, capture_a_id).await, 0);
    assert_eq!(live_items_in_capture(&db.pool, capture_b_id).await, 1);

    let deleted_a_actor: Option<Uuid> = sqlx::query_scalar(
        "SELECT actor_user_id FROM item_events WHERE item_id = $1 AND event_type = 'deleted'",
    )
    .bind(item_a_id)
    .fetch_one(&db.pool)
    .await
    .expect("deleted actor");
    assert_eq!(deleted_a_actor, Some(household.owner_id));

    let (status, undo_b) = undo_last(&app, &token).await;
    assert_eq!(status, StatusCode::OK, "{undo_b}");
    assert_eq!(undo_b["capture_id"], capture_b_id.to_string());
    assert_eq!(undo_b["removed"], 1);
    assert_eq!(live_items_in_capture(&db.pool, capture_b_id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_accepts_empty_body_with_or_without_json_content_type() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(shopping("молоко")), Ok(shopping("хлеб"))]);
    let app = app(&db.pool, ai.clone(), config());

    let first_id = voice_auto_capture(&app, &token, "купить молоко").await;
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/captures/undo-last")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::empty())
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let json: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["capture_id"], first_id.to_string());
    assert_eq!(json["removed"], 1);

    let second_id = voice_auto_capture(&app, &token, "купить хлеб").await;
    let (status, json) = undo_last(&app, &token).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["capture_id"], second_id.to_string());
    assert_eq!(json["removed"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_last_rejects_bad_content_type_invalid_json_and_invalid_author_without_undoing() {
    let db = db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let token = issue_token(&db.pool, household.household_id, &["capture:write"]).await;
    let ai = StubAi::new(vec![Ok(shopping("молоко"))]);
    let app = app(&db.pool, ai.clone(), config());
    let capture_id = voice_auto_capture(&app, &token, "купить молоко").await;

    sqlx::query("UPDATE users SET deleted_at = now() WHERE id = $1")
        .bind(household.member_id)
        .execute(&db.pool)
        .await
        .expect("soft-delete member");

    // 1. Непустое тело без Content-Type -> 415
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/captures/undo-last")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(
            json!({ "author_user_id": household.owner_id }).to_string(),
        ))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let json: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{json}");
    assert_error_envelope(&json, "unsupported_media_type");
    assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 1);

    // 2. Битый JSON, невалидный UUID, неизвестное поле -> 422
    for payload in [
        "{not json",
        r#"{"author_user_id":"not-a-uuid"}"#,
        r#"{"unknown":true}"#,
    ] {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/captures/undo-last")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(payload))
            .expect("request");
        let response = app.clone().oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let json: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "payload={payload}: {json}"
        );
        assert_error_envelope(&json, "validation_error");
        assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 1);
    }

    // 3. Чужой / удалённый / неизвестный author_user_id -> 422
    for bad_author in [foreign.owner_id, household.member_id, Uuid::now_v7()] {
        let (status, _, json) = call(
            &app,
            Method::POST,
            "/api/v1/captures/undo-last",
            Some(&token),
            Some(json!({ "author_user_id": bad_author })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "author={bad_author}: {json}"
        );
        assert_error_envelope(&json, "validation_error");
        assert_eq!(live_items_in_capture(&db.pool, capture_id).await, 1);
    }
}
