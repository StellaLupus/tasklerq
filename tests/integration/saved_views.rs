//! Интеграционные тесты сохранённых видов: БД, жизненный цикл, экспорт и REST API `/api/v1/views/*`.

use crate::support;

use std::collections::HashSet;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use support::TestHousehold;
use tasklerq::admin;
use tasklerq::config::TenancyMode;
use tasklerq::domain::models::{Actor, ListKind, UserRole};
use tasklerq::domain::search::{AssigneeFilter, DuePreset, FilterSpec, SavedViewScope};
use tasklerq::http::router::{AppState, build_router};
use tasklerq::security_audit::Audit;
use tasklerq::storage::repositories::{lists, members, saved_views};
use tower::ServiceExt;
use uuid::Uuid;

fn app_at(pool: &PgPool, now: DateTime<Utc>) -> Router {
    let state =
        AppState::new(pool.clone(), Audit::new(pool.clone())).with_clock(Arc::new(move || now));
    build_router(state)
}

async fn send_raw(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: impl Into<Body>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    if let Some(ct) = content_type {
        builder = builder.header("content-type", ct);
    }
    let req = builder.body(body.into()).expect("request");
    let resp = app.clone().oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, json)
}

fn assert_error_envelope(body: &Value) {
    let error = body
        .get("error")
        .and_then(Value::as_object)
        .unwrap_or_else(|| {
            panic!("expected JSON error envelope `{{\"error\":{{...}}}}`, got: {body}")
        });
    assert!(
        error.get("code").and_then(Value::as_str).is_some(),
        "error.code should be present: {body}"
    );
    assert!(
        error.get("message").and_then(Value::as_str).is_some(),
        "error.message should be present: {body}"
    );
}

fn item_ids(body: &Value) -> HashSet<Uuid> {
    body["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|entry| {
            Uuid::parse_str(entry["id"].as_str().expect("item id")).expect("valid item uuid")
        })
        .collect()
}

fn view_names(body: &Value) -> Vec<String> {
    body["views"]
        .as_array()
        .expect("views array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("view name").to_owned())
        .collect()
}

async fn set_user_timezone(pool: &PgPool, user_id: Uuid, tz: &str) {
    sqlx::query("UPDATE users SET timezone = $1 WHERE id = $2")
        .bind(tz)
        .bind(user_id)
        .execute(pool)
        .await
        .expect("update user timezone");
}

async fn add_extra_member(pool: &PgPool, household_id: Uuid, name: &str) -> Uuid {
    let user_id = Uuid::now_v7();
    let tg_id = support::next_telegram_id();
    let now = Utc::now();
    sqlx::query(
        "INSERT INTO users (
             id, household_id, telegram_user_id, telegram_chat_id, display_name,
             role, settings, created_at, updated_at
         )
         VALUES ($1, $2, $3, $3, $4, 'member', '{}'::jsonb, $5, $5)",
    )
    .bind(user_id)
    .bind(household_id)
    .bind(tg_id)
    .bind(name)
    .bind(now)
    .execute(pool)
    .await
    .expect("extra member");
    user_id
}

async fn create_view_via_api(app: &Router, token: &str, payload: Value) -> (StatusCode, Value) {
    support::request(
        app,
        Method::POST,
        "/api/v1/views",
        Some(token),
        Some(payload),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn views_api_crud_and_scoped_listing() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let petya = household.owner_id;
    let masha = household.member_id;

    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    // Создание household-вида «Дача» и personal-вида «Работа» (Петя).
    let (status, dacha) = create_view_via_api(
        &app,
        &token,
        json!({
            "name": "Дача",
            "scope": "household",
            "filter": { "tags": ["дача"] }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dacha}");
    let dacha_id = dacha["id"].as_str().expect("dacha id").to_owned();
    assert_eq!(dacha["scope"], "household");
    assert!(dacha["owner_user_id"].is_null());
    assert_eq!(dacha["name"], "Дача");

    let (status, work) = create_view_via_api(
        &app,
        &token,
        json!({
            "name": "Работа",
            "scope": "personal",
            "owner_user_id": petya,
            "filter": { "tags": ["работа"] }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{work}");
    let work_id = work["id"].as_str().expect("work id").to_owned();
    assert_eq!(work["scope"], "personal");
    assert_eq!(work["owner_user_id"], petya.to_string());

    // GET /api/v1/views без user_id — только household-виды.
    let (status, list_no_user) =
        support::request(&app, Method::GET, "/api/v1/views", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{list_no_user}");
    assert_eq!(view_names(&list_no_user), vec!["Дача"]);

    // GET /api/v1/views?user_id=<Петя> — household + personal Пети.
    let (status, list_petya) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/views?user_id={petya}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list_petya}");
    assert_eq!(view_names(&list_petya), vec!["Дача", "Работа"]);

    // GET /api/v1/views?user_id=<Маша> — не содержит личного вида Пети.
    let (status, list_masha) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/views?user_id={masha}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list_masha}");
    assert_eq!(view_names(&list_masha), vec!["Дача"]);

    // PATCH: обновление имени и фильтра.
    let (status, patched) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/views/{dacha_id}"),
        Some(&token),
        Some(json!({
            "name": "Дача и сад",
            "filter": { "tags": ["дача", "сад"] }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["name"], "Дача и сад");
    assert_eq!(patched["filter"]["tags"], json!(["дача", "сад"]));

    // PATCH personal-вида владельцем.
    let (status, patched_work) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/views/{work_id}?user_id={petya}"),
        Some(&token),
        Some(json!({ "name": "Офис" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched_work}");
    assert_eq!(patched_work["name"], "Офис");

    // DELETE → 204, последующий GET → 404.
    let (status, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/views/{dacha_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/views/{dacha_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error_envelope(&body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_items_resolves_dynamic_mine_and_personal_timezone() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let petya = household.owner_id;
    let masha = household.member_id;

    // 2026-12-10 15:30 UTC:
    // - Europe/Moscow (UTC+3)     = 2026-12-10 18:30 (today = 2026-12-10)
    // - Asia/Vladivostok (UTC+10) = 2026-12-11 01:30 (today = 2026-12-11)
    let now = support::utc(2026, 12, 10, 15, 30);
    set_user_timezone(&db.pool, petya, "Europe/Moscow").await;
    set_user_timezone(&db.pool, masha, "Asia/Vladivostok").await;

    let d10 = support::date(2026, 12, 10);
    let d11 = support::date(2026, 12, 11);

    let create_task = |title: &str, assignee: Option<Uuid>, due_date: chrono::NaiveDate| {
        let mut item = support::new_item(household.tasks_list_id, title);
        item.assignee_user_id = assignee;
        item.due_date = Some(due_date);
        item
    };

    let petya_d10 = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        create_task("Задача Пети 10", Some(petya), d10),
    )
    .await;
    let shared_d10 = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        create_task("Общая 10", None, d10),
    )
    .await;
    let _masha_d10 = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        create_task("Задача Маши 10", Some(masha), d10),
    )
    .await;
    let masha_d11 = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        create_task("Задача Маши 11", Some(masha), d11),
    )
    .await;
    let shared_d11 = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        create_task("Общая 11", None, d11),
    )
    .await;
    let _petya_d11 = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        create_task("Задача Пети 11", Some(petya), d11),
    )
    .await;

    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = app_at(&db.pool, now);

    let (status, created) = create_view_via_api(
        &app,
        &token,
        json!({
            "name": "Мои на сегодня",
            "scope": "household",
            "filter": {
                "assignee": "mine",
                "due": "today"
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let view_id = created["id"].as_str().expect("view id");

    // Для Пети (Москва): его и общие на 10 декабря.
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/views/{view_id}/items?user_id={petya}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        item_ids(&body),
        HashSet::from([petya_d10.id, shared_d10.id]),
        "Petya should see his and shared tasks for 2026-12-10"
    );

    // Для Маши (Владивосток): её и общие на 11 декабря.
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/views/{view_id}/items?user_id={masha}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        item_ids(&body),
        HashSet::from([masha_d11.id, shared_d11.id]),
        "Masha should see her and shared tasks for 2026-12-11"
    );

    // Без user_id — 422.
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/views/{view_id}/items"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_error_envelope(&body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn views_api_enforces_strict_auth_isolation_validation_and_conflict_rules() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let other_household = support::create_household(&db.pool).await;
    let petya = household.owner_id;
    let masha = household.member_id;

    let read_only = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let read_write =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let foreign_rw = support::issue_token(
        &db.pool,
        other_household.household_id,
        &["ha:read", "ha:write"],
    )
    .await;
    let app = support::app(&db.pool);

    // 1. 403 (ha:read) ДО 422/415 на POST и PATCH (битое тело, неверный content-type, невалидный {id}).
    let (status, body) = send_raw(
        &app,
        Method::POST,
        "/api/v1/views",
        Some(&read_only),
        Some("text/plain"),
        "not json at all",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "POST 403 before 415: {body}");
    assert_error_envelope(&body);

    let (status, body) = send_raw(
        &app,
        Method::POST,
        "/api/v1/views",
        Some(&read_only),
        Some("application/json"),
        "{broken json",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "POST 403 before 422: {body}");
    assert_error_envelope(&body);

    let (status, body) = send_raw(
        &app,
        Method::PATCH,
        "/api/v1/views/not-a-uuid",
        Some(&read_only),
        Some("text/plain"),
        "{broken",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "PATCH 403 before 422/415: {body}"
    );
    assert_error_envelope(&body);

    // 2. 404-изоляция чужого personal-вида (включая вид с assignee = mine) ДО проверки mine -> 422.
    let (status, personal_mine) = create_view_via_api(
        &app,
        &read_write,
        json!({
            "name": "Личное Пети",
            "scope": "personal",
            "owner_user_id": petya,
            "filter": { "assignee": "mine" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{personal_mine}");
    let personal_id = personal_mine["id"].as_str().expect("personal id");

    // Без user_id, с user_id Маши, из другого household — везде 404 (включая /items без user_id!).
    let forbidden_targets = [
        (read_write.as_str(), format!("/api/v1/views/{personal_id}")),
        (
            read_write.as_str(),
            format!("/api/v1/views/{personal_id}?user_id={masha}"),
        ),
        (foreign_rw.as_str(), format!("/api/v1/views/{personal_id}")),
        (
            foreign_rw.as_str(),
            format!(
                "/api/v1/views/{personal_id}?user_id={}",
                other_household.owner_id
            ),
        ),
    ];
    for (tok, uri) in &forbidden_targets {
        let (st, b) = support::request(&app, Method::GET, uri, Some(tok), None).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "GET {uri}: {b}");
        assert_error_envelope(&b);

        let (st, b) = support::request(
            &app,
            Method::PATCH,
            uri,
            Some(tok),
            Some(json!({ "name": "Взлом" })),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "PATCH {uri}: {b}");
        assert_error_envelope(&b);

        let (st, b) = support::request(&app, Method::DELETE, uri, Some(tok), None).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "DELETE {uri}: {b}");
        assert_error_envelope(&b);
    }

    let items_targets = [
        (
            read_write.as_str(),
            format!("/api/v1/views/{personal_id}/items"),
        ),
        (
            read_write.as_str(),
            format!("/api/v1/views/{personal_id}/items?user_id={masha}"),
        ),
        (
            foreign_rw.as_str(),
            format!("/api/v1/views/{personal_id}/items"),
        ),
        (
            foreign_rw.as_str(),
            format!(
                "/api/v1/views/{personal_id}/items?user_id={}",
                other_household.owner_id
            ),
        ),
    ];
    for (tok, uri) in &items_targets {
        let (st, b) = support::request(&app, Method::GET, uri, Some(tok), None).await;
        assert_eq!(
            st,
            StatusCode::NOT_FOUND,
            "GET {uri} must return 404 before mine->422: {b}"
        );
        assert_error_envelope(&b);
    }

    // 3. 422 в стандартном JSON-конверте:
    // - невалидный {id}
    for (method, uri, body) in [
        (Method::GET, "/api/v1/views/not-a-uuid", None),
        (
            Method::PATCH,
            "/api/v1/views/not-a-uuid",
            Some(json!({ "name": "X" })),
        ),
        (Method::DELETE, "/api/v1/views/not-a-uuid", None),
        (Method::GET, "/api/v1/views/not-a-uuid/items", None),
    ] {
        let (st, b) = support::request(&app, method.clone(), uri, Some(&read_write), body).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{method} {uri}: {b}");
        assert_error_envelope(&b);
    }

    // - чужой или неактивный user_id / owner_user_id
    let foreign_user = other_household.owner_id;
    let deleted_user = add_extra_member(&db.pool, household.household_id, "Удалённый").await;
    sqlx::query("UPDATE users SET deleted_at = NOW() WHERE id = $1")
        .bind(deleted_user)
        .execute(&db.pool)
        .await
        .expect("soft delete user");

    for bad_uid in [foreign_user, deleted_user] {
        let (st, b) = support::request(
            &app,
            Method::GET,
            &format!("/api/v1/views?user_id={bad_uid}"),
            Some(&read_write),
            None,
        )
        .await;
        assert_eq!(
            st,
            StatusCode::UNPROCESSABLE_ENTITY,
            "list user_id={bad_uid}: {b}"
        );
        assert_error_envelope(&b);

        let (st, b) = create_view_via_api(
            &app,
            &read_write,
            json!({
                "name": "Плохой владелец",
                "scope": "personal",
                "owner_user_id": bad_uid,
                "filter": {}
            }),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::UNPROCESSABLE_ENTITY,
            "create owner_user_id={bad_uid}: {b}"
        );
        assert_error_envelope(&b);
    }

    // - personal без owner_user_id и household с owner_user_id
    let (st, b) = create_view_via_api(
        &app,
        &read_write,
        json!({
            "name": "Без владельца",
            "scope": "personal",
            "filter": {}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_error_envelope(&b);

    let (st, b) = create_view_via_api(
        &app,
        &read_write,
        json!({
            "name": "Лишний владелец",
            "scope": "household",
            "owner_user_id": petya,
            "filter": {}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_error_envelope(&b);

    // - PATCH с scope или owner_user_id -> 422 в JSON-конверте, вид не меняется
    for forbidden_patch in [
        json!({ "name": "Смена scope", "scope": "household" }),
        json!({ "name": "Смена owner", "owner_user_id": masha }),
    ] {
        let (st, b) = support::request(
            &app,
            Method::PATCH,
            &format!("/api/v1/views/{personal_id}?user_id={petya}"),
            Some(&read_write),
            Some(forbidden_patch),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
        assert_error_envelope(&b);
    }
    let (st, still_same) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/views/{personal_id}?user_id={petya}"),
        Some(&read_write),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{still_same}");
    assert_eq!(still_same["name"], "Личное Пети");
    assert_eq!(still_same["scope"], "personal");
    assert_eq!(still_same["owner_user_id"], petya.to_string());

    // 4. 409 Conflict: дубликат имени в другом регистре и 21-й вид в области.
    let (st, b) = create_view_via_api(
        &app,
        &read_write,
        json!({
            "name": "ЛИЧНОЕ ПЕТИ",
            "scope": "personal",
            "owner_user_id": petya,
            "filter": {}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "duplicate personal name: {b}");
    assert_error_envelope(&b);

    // Добиваем personal Пети до 20 (1 уже есть).
    for idx in 2..=20 {
        let (st, b) = create_view_via_api(
            &app,
            &read_write,
            json!({
                "name": format!("Личный {idx}"),
                "scope": "personal",
                "owner_user_id": petya,
                "filter": {}
            }),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "personal #{idx}: {b}");
    }
    let (st, b) = create_view_via_api(
        &app,
        &read_write,
        json!({
            "name": "Личный 21",
            "scope": "personal",
            "owner_user_id": petya,
            "filter": {}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "21st personal view: {b}");
    assert_error_envelope(&b);

    // Household: дубликат имени в другом регистре и 21-й вид.
    let (st, b) = create_view_via_api(
        &app,
        &read_write,
        json!({
            "name": "Семейный 1",
            "scope": "household",
            "filter": {}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let (st, b) = create_view_via_api(
        &app,
        &read_write,
        json!({
            "name": "семейный 1",
            "scope": "household",
            "filter": {}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "duplicate household name: {b}");
    assert_error_envelope(&b);

    for idx in 2..=20 {
        let (st, b) = create_view_via_api(
            &app,
            &read_write,
            json!({
                "name": format!("Семейный {idx}"),
                "scope": "household",
                "filter": {}
            }),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "household #{idx}: {b}");
    }
    let (st, b) = create_view_via_api(
        &app,
        &read_write,
        json!({
            "name": "Семейный 21",
            "scope": "household",
            "filter": {}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "21st household view: {b}");
    assert_error_envelope(&b);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn members_detach_clears_personal_views_on_remove_and_leave_keeping_household_views() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let leaving_member = add_extra_member(&db.pool, household.household_id, "Уходящий").await;
    let now = Utc::now();

    let mut conn = db.pool.acquire().await.expect("conn");
    // Создаём семейный вид и личные виды для удаляемого и выходящего участников.
    let hh_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "Дача",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("household view");
    let removed_personal = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(household.member_id),
        "Работа удаляемого",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("removed personal view");
    let leaving_personal = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(leaving_member),
        "Моё выходящего",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("leaving personal view");
    drop(conn);

    // 1. Удаление участника владельцем (members::remove).
    let mut tx = db.pool.begin().await.expect("tx");
    members::remove(
        &mut tx,
        household.household_id,
        &household.owner(),
        household.member_id,
        now,
    )
    .await
    .expect("remove member");
    tx.commit().await.expect("commit");

    let remaining_removed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM saved_views WHERE id = $1")
            .bind(removed_personal.id)
            .fetch_one(&db.pool)
            .await
            .expect("count");
    assert_eq!(
        remaining_removed, 0,
        "personal view must be deleted on members::remove"
    );

    // 2. Выход участника (members::leave).
    let mut tx = db.pool.begin().await.expect("tx");
    let leaving_actor = Actor::user(leaving_member, UserRole::Member);
    members::leave(&mut tx, household.household_id, &leaving_actor, now)
        .await
        .expect("leave member");
    tx.commit().await.expect("commit");

    let remaining_leaving: i64 =
        sqlx::query_scalar("SELECT count(*) FROM saved_views WHERE id = $1")
            .bind(leaving_personal.id)
            .fetch_one(&db.pool)
            .await
            .expect("count");
    assert_eq!(
        remaining_leaving, 0,
        "personal view must be deleted on members::leave"
    );

    // Семейный вид сохранился.
    let mut conn = db.pool.acquire().await.expect("conn");
    let visible = saved_views::list_household(&mut conn, household.household_id)
        .await
        .expect("list household views");
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, hh_view.id);
    assert_eq!(visible[0].name, "Дача");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archived_list_degrades_gracefully_and_allows_renaming_view() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    // Создаём отдельный список, добавляем задачу, создаём вид по этому списку.
    let mut conn = db.pool.acquire().await.expect("conn");
    let extra_list = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Tasks,
        "Ремонт",
        now,
    )
    .await
    .expect("create extra list");
    drop(conn);

    let _task = support::create_item(
        &db.pool,
        &household,
        extra_list.id,
        &household.owner(),
        support::new_item(extra_list.id, "Покрасить стены"),
    )
    .await;

    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, created) = create_view_via_api(
        &app,
        &token,
        json!({
            "name": "Дела по ремонту",
            "scope": "household",
            "filter": { "list_id": extra_list.id }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let view_id = created["id"].as_str().expect("view id");

    // Архивируем список.
    let mut conn = db.pool.acquire().await.expect("conn");
    lists::update(
        &mut conn,
        household.household_id,
        extra_list.id,
        None,
        Some(true),
        true,
        now,
    )
    .await
    .expect("archive list");
    drop(conn);

    // GET /items -> 200 с пустым списком (без 500/422).
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/views/{view_id}/items"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().expect("items").len(), 0);

    // PATCH только с { "name": "..." } успешно переименовывает вид.
    let (status, renamed) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/views/{view_id}"),
        Some(&token),
        Some(json!({ "name": "Старый ремонт" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["name"], "Старый ремонт");
    assert_eq!(renamed["filter"]["list_id"], extra_list.id.to_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_export_includes_saved_views_without_secrets_or_deleted_user_orphans() {
    let db = support::db().await;
    let household: TestHousehold = support::create_household(&db.pool).await;
    let other_household: TestHousehold = support::create_household(&db.pool).await;
    let orphan_user = add_extra_member(&db.pool, household.household_id, "Сирота").await;
    let now = Utc::now();

    // Выпускаем токен, чтобы проверить отсутствие секрета/хеша в экспорте.
    let raw_token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;

    let mut conn = db.pool.acquire().await.expect("conn");
    let hh_view = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Household,
        None,
        "Семейный вид",
        FilterSpec {
            due: Some(DuePreset::Today),
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("household view");
    let active_personal = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(household.owner_id),
        "Личный активного",
        FilterSpec {
            assignee: AssigneeFilter::Mine,
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("active personal view");
    let orphan_personal = saved_views::create(
        &mut conn,
        household.household_id,
        SavedViewScope::Personal,
        Some(orphan_user),
        "Личный удалённого",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("orphan personal view");
    let _foreign_view = saved_views::create(
        &mut conn,
        other_household.household_id,
        SavedViewScope::Household,
        None,
        "Чужой вид",
        FilterSpec::default(),
        now,
    )
    .await
    .expect("foreign view");
    drop(conn);

    // Моделируем мягко удалённого пользователя с оставшейся строкой в saved_views.
    sqlx::query("UPDATE users SET deleted_at = NOW() WHERE id = $1")
        .bind(orphan_user)
        .execute(&db.pool)
        .await
        .expect("soft delete orphan user");

    let export = admin::export(
        &db.pool,
        TenancyMode::Multi,
        Some(household.household_id),
        now,
    )
    .await
    .expect("admin export");

    let json = serde_json::to_value(&export).expect("serialize export");
    let serialized = serde_json::to_string(&json).expect("json string");
    let token_hash = tasklerq::auth::tokens::hash_token(&raw_token);
    assert!(
        !serialized.contains(&raw_token),
        "export must not contain raw token"
    );
    assert!(
        !serialized.contains(&token_hash),
        "export must not contain token hash"
    );
    assert!(
        !serialized.contains("token_hash"),
        "export must not contain token hashes"
    );

    let exported_views = json["saved_views"]
        .as_array()
        .expect("saved_views array in export");
    let exported_ids: HashSet<Uuid> = exported_views
        .iter()
        .map(|v| Uuid::parse_str(v["id"].as_str().expect("id")).expect("uuid"))
        .collect();
    assert_eq!(
        exported_ids,
        HashSet::from([hh_view.id, active_personal.id]),
        "export must include household + active personal views and exclude orphan/foreign views: {exported_views:?}"
    );
    assert!(!exported_ids.contains(&orphan_personal.id));

    for view in exported_views {
        for field in [
            "id",
            "scope",
            "owner_user_id",
            "name",
            "filter",
            "created_at",
            "updated_at",
        ] {
            assert!(
                view.get(field).is_some(),
                "exported saved_view missing `{field}`: {view}"
            );
        }
    }
}
