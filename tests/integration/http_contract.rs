//! Contract-тесты единого формата ошибок и request ID.

use crate::support;

use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::post;
use chrono::{DateTime, TimeZone, Utc};
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use tasklerq::domain::models::{Item, ItemPriority, ItemSource, ItemStatus};
use tasklerq::http::api::dto::{ItemResponse, UpdateSavedViewRequest};
use tasklerq::http::api::{ApiJson, OptionalApiJson};
use tasklerq::http::router::{AppState, build_router};
use tasklerq::security_audit::Audit;
use tower::ServiceExt;
use uuid::Uuid;

fn test_app() -> Router {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(100))
        .connect_lazy("postgres://tasklerq:password@127.0.0.1:1/tasklerq")
        .expect("lazy pool should be valid");
    build_router(AppState::new(pool.clone(), Audit::new(pool)))
}

async fn send(request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = test_app()
        .oneshot(request)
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
    let json = serde_json::from_slice(&bytes).expect("response should be JSON");
    (status, headers, json)
}

#[tokio::test]
async fn unknown_route_uses_error_envelope_and_echoes_request_id() {
    let request = Request::builder()
        .uri("/missing")
        .header("x-request-id", "req-123")
        .body(Body::empty())
        .expect("request should build");

    let (status, headers, json) = send(request).await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        headers
            .get("x-request-id")
            .and_then(|value| value.to_str().ok()),
        Some("req-123")
    );
    assert_eq!(json["error"]["code"], "not_found");
    assert!(json["error"]["message"].is_string());
    assert!(json["error"]["details"].is_object());
    assert_eq!(json["error"]["request_id"], "req-123");
}

#[tokio::test]
async fn request_id_is_generated_when_missing() {
    let request = Request::builder()
        .uri("/missing")
        .body(Body::empty())
        .expect("request should build");

    let (status, headers, json) = send(request).await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    let header = headers
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .expect("request id header should be present");
    assert!(Uuid::parse_str(header).is_ok(), "generated id must be UUID");
    assert_eq!(json["error"]["request_id"], header);
}

#[tokio::test]
async fn unsafe_request_id_is_replaced() {
    let request = Request::builder()
        .uri("/missing")
        .header("x-request-id", "bad id with spaces")
        .body(Body::empty())
        .expect("request should build");

    let (_, headers, json) = send(request).await;

    let header = headers
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .expect("request id header should be present");
    assert_ne!(header, "bad id with spaces");
    assert!(Uuid::parse_str(header).is_ok());
    assert_eq!(json["error"]["request_id"], header);
}

#[tokio::test]
async fn method_not_allowed_uses_error_envelope() {
    let request = Request::builder()
        .method("POST")
        .uri("/health/live")
        .body(Body::empty())
        .expect("request should build");

    let (status, _, json) = send(request).await;

    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(json["error"]["code"], "method_not_allowed");
    assert!(json["error"]["request_id"].is_string());
}

#[tokio::test]
async fn health_live_returns_version_and_time() {
    let request = Request::builder()
        .uri("/health/live")
        .body(Body::empty())
        .expect("request should build");

    let (status, headers, json) = send(request).await;

    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("x-request-id").is_some());
    assert_eq!(json["status"], "ok");
    assert_eq!(json["version"], env!("CARGO_PKG_VERSION"));
    let time = json["time"].as_str().expect("time should be a string");
    DateTime::parse_from_rfc3339(time).expect("time should be RFC 3339");
}

#[tokio::test]
async fn health_ready_reports_unavailable_database() {
    let request = Request::builder()
        .uri("/health/ready")
        .body(Body::empty())
        .expect("request should build");

    let (status, _, json) = send(request).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json["error"]["code"], "service_unavailable");
    assert!(json["error"]["request_id"].is_string());
    assert!(
        !json.to_string().contains("password"),
        "error must not leak the database URL"
    );
}

#[test]
fn item_object_exposes_event_end_fields() {
    let moment = |hour: u32, minute: u32| {
        Utc.with_ymd_and_hms(2026, 11, 11, hour, minute, 0)
            .single()
            .expect("fixed moment")
    };
    let now = moment(10, 0);
    let item = Item {
        id: Uuid::nil(),
        household_id: Uuid::nil(),
        list_id: Uuid::nil(),
        title: "Маникюр".into(),
        notes: None,
        status: ItemStatus::Open,
        priority: ItemPriority::Normal,
        due_at: Some(moment(14, 0)),
        due_date: None,
        end_at: Some(moment(15, 30)),
        end_date: None,
        assignee_user_id: None,
        created_by_user_id: None,
        source: ItemSource::Api,
        capture_id: None,
        completed_at: None,
        completed_by_user_id: None,
        quantity: None,
        unit: None,
        category_id: None,
        position: 0,
        version: 1,
        recurrence: None,
        reminder_mode: tasklerq::domain::models::ItemReminderMode::Default,
        reminder_offsets: None,
        remind_at: None,
        created_at: now,
        updated_at: now,
        deleted_at: None,
        tags: Vec::new(),
        subtasks: Vec::new(),
    };

    let json = serde_json::to_value(ItemResponse::from(item)).expect("item response serializes");

    assert_eq!(json["due_at"], "2026-11-11T14:00:00Z");
    assert_eq!(json["end_at"], "2026-11-11T15:30:00Z");
    assert_eq!(json["end_date"], Value::Null);
    assert!(
        json.as_object()
            .expect("item object")
            .contains_key("end_date"),
        "the Item object must always expose end_date"
    );
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionalPayload {
    #[serde(default)]
    author_user_id: Option<Uuid>,
}

fn optional_json_app(limit: usize) -> Router {
    async fn handler(OptionalApiJson(body): OptionalApiJson<OptionalPayload>) -> Json<Value> {
        match body {
            Some(payload) => Json(json!({
                "present": true,
                "author_user_id": payload.author_user_id,
            })),
            None => Json(json!({ "present": false })),
        }
    }

    Router::new().route(
        "/optional",
        post(handler).layer(DefaultBodyLimit::max(limit)),
    )
}

async fn send_optional(
    app: &Router,
    content_type: Option<&str>,
    body: impl Into<Body>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method("POST").uri("/optional");
    if let Some(ct) = content_type {
        builder = builder.header("content-type", ct);
    }
    let response = app
        .clone()
        .oneshot(builder.body(body.into()).expect("request should build"))
        .await
        .expect("router should respond");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body should be readable")
        .to_bytes();
    let json = serde_json::from_slice(&bytes).expect("response should be JSON");
    (status, json)
}

#[tokio::test]
async fn optional_api_json_accepts_empty_and_whitespace_bodies_with_any_content_type() {
    let app = optional_json_app(1024);

    for content_type in [None, Some("application/json"), Some("text/plain")] {
        for payload in ["", "   \t\r\n "] {
            let (status, json) = send_optional(&app, content_type, payload).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "ct={content_type:?} payload={payload:?}: {json}"
            );
            assert_eq!(json["present"], false);
        }
    }
}

#[tokio::test]
async fn optional_api_json_parses_json_media_types() {
    let app = optional_json_app(1024);
    let user_id = Uuid::now_v7();
    let payload = json!({ "author_user_id": user_id }).to_string();

    for content_type in [
        "application/json",
        "application/json; charset=utf-8",
        "APPLICATION/PROBLEM+JSON",
        "application/problem+json; charset=utf-8",
    ] {
        let (status, json) = send_optional(&app, Some(content_type), payload.clone()).await;
        assert_eq!(status, StatusCode::OK, "ct={content_type}: {json}");
        assert_eq!(json["present"], true);
        assert_eq!(json["author_user_id"], user_id.to_string());
    }
}

#[tokio::test]
async fn optional_api_json_rejects_non_empty_body_without_json_content_type() {
    let app = optional_json_app(1024);
    let payload = r#"{"author_user_id":null}"#;

    for content_type in [
        None,
        Some("text/plain"),
        Some("application/+json"),
        Some("application/+json; charset=utf-8"),
        Some("application/ +json"),
        Some("application/foo bar+json"),
        Some("application/foo/bar+json"),
        Some("text/problem+json"),
    ] {
        let (status, json) = send_optional(&app, content_type, payload).await;
        assert_eq!(
            status,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "ct={content_type:?}: {json}"
        );
        assert_eq!(json["error"]["code"], "unsupported_media_type");
        assert!(json["error"]["message"].is_string());
        assert!(json["error"]["details"].is_object());
    }
}

#[tokio::test]
async fn optional_api_json_rejects_invalid_json_uuid_and_unknown_fields() {
    let app = optional_json_app(1024);

    for payload in [
        "{not json",
        r#"{"author_user_id":"not-a-uuid"}"#,
        r#"{"unknown":true}"#,
    ] {
        let (status, json) = send_optional(&app, Some("application/json"), payload).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "payload={payload}: {json}"
        );
        assert_eq!(json["error"]["code"], "validation_error");
        assert!(json["error"]["message"].is_string());
        assert!(json["error"]["details"].is_object());
    }
}

#[tokio::test]
async fn optional_api_json_rejects_payload_over_body_limit_with_413() {
    let app = optional_json_app(32);
    let payload = format!(r#"{{"author_user_id":"{}"}}"#, Uuid::now_v7());
    assert!(payload.len() > 32);

    let (status, json) = send_optional(&app, Some("application/json"), payload).await;

    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{json}");
    assert_eq!(json["error"]["code"], "payload_too_large");
    assert!(json["error"]["message"].is_string());
    assert!(json["error"]["details"].is_object());
}

#[tokio::test]
async fn api_json_uses_error_envelope_for_unknown_fields_media_type_and_limit() {
    async fn handler(ApiJson(body): ApiJson<UpdateSavedViewRequest>) -> Json<Value> {
        Json(json!({ "name": body.name }))
    }

    let app = Router::new().route("/strict", post(handler).layer(DefaultBodyLimit::max(64)));

    let send_strict = |content_type: &'static str, body: &'static str| {
        let app = app.clone();
        async move {
            let request = Request::builder()
                .method("POST")
                .uri("/strict")
                .header("content-type", content_type)
                .body(Body::from(body))
                .expect("request should build");
            let response = app.oneshot(request).await.expect("router should respond");
            let status = response.status();
            let bytes = response
                .into_body()
                .collect()
                .await
                .expect("body should be readable")
                .to_bytes();
            let json: Value = serde_json::from_slice(&bytes).expect("response should be JSON");
            (status, json)
        }
    };

    let (status, json) = send_strict("application/json", r#"{"scope":"personal"}"#).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{json}");
    assert_eq!(json["error"]["code"], "validation_error");

    let (status, json) = send_strict("text/plain", r#"{"name":"x"}"#).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{json}");
    assert_eq!(json["error"]["code"], "unsupported_media_type");

    let (status, json) = send_strict(
        "application/json",
        r#"{"name":"0123456789012345678901234567890123456789012345678901234567890123456789"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{json}");
    assert_eq!(json["error"]["code"], "payload_too_large");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_auth_rejects_missing_scope_before_api_json() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let read_token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let app = support::app(&db.pool);
    let view_id = Uuid::now_v7();

    for (method, uri, content_type, body) in [
        ("POST", "/api/v1/views".to_owned(), "text/plain", "{bad"),
        (
            "POST",
            "/api/v1/views".to_owned(),
            "application/json",
            "{bad",
        ),
        (
            "PATCH",
            format!("/api/v1/views/{view_id}"),
            "text/plain",
            "{bad",
        ),
        (
            "PATCH",
            format!("/api/v1/views/{view_id}"),
            "application/json",
            r#"{"scope":"personal"}"#,
        ),
        (
            "POST",
            "/api/v1/shopping/categories".to_owned(),
            "text/plain",
            "{bad",
        ),
        (
            "POST",
            "/api/v1/shopping/categories".to_owned(),
            "application/json",
            r#"{"name":"Отдел","unknown":true}"#,
        ),
        (
            "PATCH",
            "/api/v1/shopping/categories/not-a-uuid".to_owned(),
            "application/json",
            "{bad",
        ),
        (
            "DELETE",
            "/api/v1/shopping/categories/not-a-uuid".to_owned(),
            "application/json",
            "",
        ),
        (
            "PUT",
            "/api/v1/shopping/categories/order".to_owned(),
            "application/json",
            "{bad",
        ),
        (
            "POST",
            "/api/v1/shopping/stores".to_owned(),
            "application/json",
            "{bad",
        ),
        (
            "PATCH",
            "/api/v1/shopping/stores/not-a-uuid".to_owned(),
            "application/json",
            "{bad",
        ),
        (
            "DELETE",
            "/api/v1/shopping/stores/not-a-uuid".to_owned(),
            "application/json",
            "",
        ),
        (
            "PUT",
            "/api/v1/shopping/stores/not-a-uuid/order".to_owned(),
            "application/json",
            "{bad",
        ),
        (
            "POST",
            "/api/v1/lists/not-a-uuid/items".to_owned(),
            "application/json",
            "{bad",
        ),
        (
            "PATCH",
            "/api/v1/items/not-a-uuid".to_owned(),
            "application/json",
            "{bad",
        ),
        (
            "PATCH",
            "/api/v1/members/not-a-uuid/notifications".to_owned(),
            "application/json",
            "{bad",
        ),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(&uri)
            .header("authorization", format!("Bearer {read_token}"))
            .header("content-type", content_type)
            .body(Body::from(body))
            .expect("request should build");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("router should respond");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body should be readable")
            .to_bytes();
        let json: Value = serde_json::from_slice(&bytes).expect("response should be JSON");
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{method} {uri} ({content_type}): {json}"
        );
        assert_eq!(json["error"]["code"], "forbidden");
    }
}
