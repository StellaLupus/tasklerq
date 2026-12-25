//! Контрактные интеграционные тесты REST API v1.

use crate::support;

use std::collections::HashSet;

use axum::http::{Method, StatusCode};
use chrono::{Duration, TimeZone, Utc};
use serde_json::{Value, json};
use tasklerq::auth::tokens::hash_token;
use tasklerq::domain::recurrence::Due;
use tasklerq::storage::repositories::{items, tokens};
use uuid::Uuid;

async fn issue_token_with(
    pool: &sqlx::PgPool,
    household_id: Uuid,
    scopes: &[&str],
    expires_at: Option<chrono::DateTime<Utc>>,
    revoked: bool,
) -> String {
    let token = format!("tlq_test_{}", Uuid::now_v7());
    let scopes: Vec<String> = scopes.iter().map(|scope| (*scope).to_owned()).collect();
    let prefix: String = token.chars().take(12).collect();
    let mut conn = pool.acquire().await.expect("connection");
    let created = tokens::create(
        &mut conn,
        household_id,
        "contract token",
        &hash_token(&token),
        &prefix,
        &scopes,
        expires_at,
        None,
        Utc::now(),
    )
    .await
    .expect("token");
    if revoked {
        sqlx::query("UPDATE api_tokens SET revoked_at = now() WHERE id = $1")
            .bind(created.id)
            .execute(&mut *conn)
            .await
            .expect("revoke");
    }
    token
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authentication_and_scopes_are_enforced() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let app = support::app(&db.pool);
    let read_token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let write_token = support::issue_token(&db.pool, household.household_id, &["ha:write"]).await;
    let expired = issue_token_with(
        &db.pool,
        household.household_id,
        &["ha:read", "ha:write"],
        Some(Utc::now() - Duration::hours(1)),
        false,
    )
    .await;
    let revoked = issue_token_with(
        &db.pool,
        household.household_id,
        &["ha:read", "ha:write"],
        None,
        true,
    )
    .await;

    for token in [
        None,
        Some("nope"),
        Some(expired.as_str()),
        Some(revoked.as_str()),
    ] {
        let (status, body) =
            support::request(&app, Method::GET, "/api/v1/lists", token, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "token: {token:?}");
        assert_eq!(body["error"]["code"], "unauthorized");
        assert!(body["error"]["request_id"].is_string());
    }

    let (status, _) =
        support::request(&app, Method::GET, "/api/v1/lists", Some(&read_token), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists",
        Some(&read_token),
        Some(json!({"kind": "checklist", "name": "Чтение"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "forbidden");

    let (status, _) =
        support::request(&app, Method::GET, "/api/v1/lists", Some(&write_token), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let foreign_token =
        support::issue_token(&db.pool, foreign.household_id, &["ha:read", "ha:write"]).await;
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{}", Uuid::now_v7()),
        Some(&foreign_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_and_item_crud_contract() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let foreign_token =
        support::issue_token(&db.pool, foreign.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, household_body) =
        support::request(&app, Method::GET, "/api/v1/household", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        household_body["household"]["id"],
        household.household_id.to_string()
    );
    assert_eq!(
        household_body["members"].as_array().expect("members").len(),
        2
    );

    let (status, lists) =
        support::request(&app, Method::GET, "/api/v1/lists", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(lists.as_array().expect("lists").len(), 3);

    let (status, created_list) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists",
        Some(&token),
        Some(json!({"kind": "checklist", "name": "Дача"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let list_id = created_list["id"].as_str().expect("list id").to_owned();
    assert_eq!(created_list["name"], "Дача");
    assert_eq!(created_list["kind"], "checklist");

    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists",
        Some(&token),
        Some(json!({"kind": "tasks", "name": "Ещё задачи"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "validation_error");

    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists",
        Some(&token),
        Some(json!({"kind": "checklist", "name": "дача"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "conflict");

    let (status, renamed) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/lists/{list_id}"),
        Some(&token),
        Some(json!({"name": "Дача 2"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(renamed["name"], "Дача 2");

    let (status, archived) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/lists/{list_id}"),
        Some(&token),
        Some(json!({"is_archived": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(archived["is_archived"], true);
    let (status, _) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/lists/{list_id}/items"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/lists/{list_id}"),
        Some(&token),
        Some(json!({"is_archived": false})),
    )
    .await;

    let (status, item) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{list_id}/items"),
        Some(&token),
        Some(json!({
            "title": "Купить гвозди",
            "notes": "Длинные",
            "priority": "high",
            "tags": ["Дом", "дом", "Дача"],
            "subtasks": [{"title": "Проверить наличие"}],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create item: {item}");
    let item_id = item["id"].as_str().expect("item id").to_owned();
    assert_eq!(item["version"], 1);
    assert_eq!(item["status"], "open");
    assert_eq!(item["tags"].as_array().expect("tags").len(), 2);
    assert_eq!(item["subtask_progress"]["done"], 0);
    assert_eq!(item["subtask_progress"]["total"], 1);

    let (status, fetched) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["title"], "Купить гвозди");

    let (status, updated) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({"version": 1, "title": "Купить саморезы", "due_date": "2026-11-15"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["title"], "Купить саморезы");
    assert_eq!(updated["version"], 2);

    // Повторный PATCH без фактических изменений не двигает версию, не
    // обновляет `updated_at` и не пишет событие.
    let item_uuid = Uuid::parse_str(&item_id).expect("item uuid");
    let events_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM item_events WHERE item_id = $1")
            .bind(item_uuid)
            .fetch_one(&db.pool)
            .await
            .expect("event count");
    let (status, unchanged) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({"version": 2, "title": "Купить саморезы", "due_date": "2026-11-15"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "no-op patch: {unchanged}");
    assert_eq!(unchanged["version"], 2);
    assert_eq!(unchanged["title"], "Купить саморезы");
    assert_eq!(unchanged["updated_at"], updated["updated_at"]);
    let events_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM item_events WHERE item_id = $1")
            .bind(item_uuid)
            .fetch_one(&db.pool)
            .await
            .expect("event count");
    assert_eq!(events_after, events_before);

    // Проверка `version` идёт раньше определения no-op: тот же PATCH без
    // фактических изменений, но с устаревшей `version`, даёт `409`, а не `200`.
    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({"version": 1, "title": "Купить саморезы", "due_date": "2026-11-15"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "stale no-op patch: {body}");
    assert_eq!(body["error"]["code"], "conflict");
    assert_eq!(body["error"]["details"]["current_version"], 2);

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({"version": 1, "title": "Устаревшая версия"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "conflict");
    assert_eq!(body["error"]["details"]["current_version"], 2);
    assert_eq!(body["error"]["details"]["item"]["title"], "Купить саморезы");

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({
            "version": 2,
            "due_at": "2026-11-15T10:00:00Z",
            "due_date": "2026-11-15"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "validation_error");

    let (status, completed) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{item_id}/complete"),
        Some(&token),
        Some(json!({"version": 2})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(completed["status"], "done");
    assert!(completed["completed_at"].is_string());

    let (status, repeated) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{item_id}/complete"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(repeated["version"], completed["version"]);

    let (status, reopened) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{item_id}/reopen"),
        Some(&token),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reopened["status"], "open");
    assert_eq!(reopened["due_date"], "2026-11-15");

    let (status, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, restored) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{item_id}/undo"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(restored["deleted_at"].is_null());
    let (status, _) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, shopping) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.shopping_list_id),
        Some(&token),
        Some(json!({"title": "Сахар", "quantity": 2.5, "unit": "кг"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(shopping["quantity"], 2.5);
    assert_eq!(shopping["unit"], "кг");

    let (status, body) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.shopping_list_id),
        Some(&token),
        Some(json!({"title": "Ноль", "quantity": 0})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "validation_error");

    let (status, _) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", Uuid::now_v7()),
        Some(&token),
        Some(json!({"title": "Без списка"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{item_id}"),
        Some(&foreign_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&foreign_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/lists/{list_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/lists/{list_id}/items"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/lists/{}", household.tasks_list_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "conflict");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_and_snapshot_contract() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    // Начало календарного окна снапшота — «сегодня» в поясе household
    // (Europe/Moscow), поэтому дата события задаётся от текущего момента, а не
    // константой: иначе тест краснеет, как только эта дата станет прошлой.
    let today = Utc::now()
        .with_timezone(&chrono_tz::Europe::Moscow)
        .date_naive();
    let calendar_due = today + Duration::days(1);
    let calendar_end = calendar_due + Duration::days(30);

    let (status, first) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({"title": "Найти молоко", "due_date": "2026-11-20"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let first_id = first["id"].as_str().expect("item id").to_owned();
    let (status, second) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({"title": "Найти сыр"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let second_id = second["id"].as_str().expect("item id").to_owned();
    support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{second_id}/complete"),
        Some(&token),
        None,
    )
    .await;
    let (status, calendar_item) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(
            json!({"title": "Календарная", "due_date": calendar_due.format("%Y-%m-%d").to_string()}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let calendar_item_id = calendar_item["id"].as_str().expect("item id").to_owned();
    let (status, _) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({"title": "Найти ключи"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, search) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?q=Найти&limit=1",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(search["items"].as_array().expect("items").len(), 1);
    assert!(search["items"][0]["list_name"].is_string());
    assert!(search["items"][0]["rank"].is_number());
    let cursor = search["next_cursor"]
        .as_str()
        .expect("next cursor")
        .to_owned();

    let (status, page) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?q=Найти&limit=1&cursor={cursor}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["items"].as_array().expect("items").len(), 1);
    assert_ne!(page["items"][0]["id"], search["items"][0]["id"]);

    let (status, all) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?q=Найти&status=all",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        all["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|item| item["id"] == second_id)
    );

    for uri in [
        "/api/v1/search?status=weird",
        "/api/v1/search?limit=0",
        "/api/v1/search?limit=abc",
        "/api/v1/search?cursor=not-base64",
        "/api/v1/search?list_id=nope",
        "/api/v1/search?due_from=2026-13-01",
    ] {
        let (status, body) = support::request(&app, Method::GET, uri, Some(&token), None).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "unexpected status for {uri}: {body}"
        );
        assert_eq!(body["error"]["code"], "validation_error");
    }

    let (status, snapshot) =
        support::request(&app, Method::GET, "/api/v1/snapshot", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(snapshot["lists"].as_array().expect("lists").len(), 3);
    assert!(snapshot["server_time"].is_string());
    let next_since = snapshot["next_since"]
        .as_str()
        .expect("next_since")
        .to_owned();
    assert_eq!(
        snapshot["deleted_item_ids"]
            .as_array()
            .expect("deleted")
            .len(),
        0
    );
    assert!(
        snapshot["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|item| item["id"] == first_id)
    );

    let (status, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/items/{first_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, incremental) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/snapshot?since={next_since}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let deleted = incremental["deleted_item_ids"]
        .as_array()
        .expect("deleted ids");
    assert_eq!(deleted, &vec![json!(first_id)]);
    assert!(
        !incremental["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|item| item["id"] == first_id)
    );

    let (status, with_calendar) = support::request(
        &app,
        Method::GET,
        &format!(
            "/api/v1/snapshot?calendar_end={}",
            calendar_end.format("%Y-%m-%d")
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        with_calendar["calendar_events"]
            .as_array()
            .expect("calendar events")
            .iter()
            .any(|event| event["item_id"] == calendar_item_id)
    );

    for uri in [
        "/api/v1/snapshot?since=nope",
        "/api/v1/snapshot?calendar_end=nope",
    ] {
        let (status, body) = support::request(&app, Method::GET, uri, Some(&token), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "validation_error");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_without_action_returns_conflict() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, item) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({"title": "Отменяемая"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let item_id = item["id"].as_str().expect("item id").to_owned();

    let (status, _) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{item_id}/undo"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{item_id}/undo"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "conflict");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_resources_and_households_are_not_leaked() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);
    let missing = Uuid::now_v7();

    for uri in [
        format!("/api/v1/items/{missing}"),
        format!("/api/v1/lists/{missing}/items"),
    ] {
        let (status, body) = support::request(&app, Method::GET, &uri, Some(&token), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "not_found");
    }

    let (status, _) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{missing}"),
        Some(&token),
        Some(json!({"version": 1, "title": "Нет"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{missing}/complete"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
}

// 0018-shared-tasks 2.1: фильтр по исполнителю в API остаётся буквальным и
// не включает общие задачи (без исполнителя).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_assignee_filter_excludes_shared_tasks() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, personal) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({"title": "Личная задача", "assignee_user_id": household.member_id})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({"title": "Общая задача"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, search) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?assignee_user_id={}", household.member_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = search["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("item id"))
        .collect();
    assert_eq!(
        ids,
        vec![personal["id"].as_str().expect("item id")],
        "the assignee filter must return only that assignee's tasks, not shared ones"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_due_bounds_use_household_timezone() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    // Household — Europe/Moscow (UTC+3). 2 ноября 01:00 MSK — это
    // 2026-11-01T22:00Z, а 3 ноября 02:30 MSK — 2026-11-02T23:30Z.
    let cases = [
        (
            json!({"title": "Рано 2 ноября", "due_at": "2026-11-01T22:00:00Z"}),
            true,
        ),
        (
            json!({"title": "Поздно 3 ноября", "due_at": "2026-11-02T23:30:00Z"}),
            false,
        ),
        (
            json!({"title": "Вседневная 2 ноября", "due_date": "2026-11-02"}),
            true,
        ),
        (
            json!({"title": "Вечер 1 ноября", "due_at": "2026-11-01T20:59:00Z"}),
            false,
        ),
    ];
    let mut ids = Vec::new();
    for (body, _) in &cases {
        let (status, item) = support::request(
            &app,
            Method::POST,
            &format!("/api/v1/lists/{}/items", household.tasks_list_id),
            Some(&token),
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        ids.push(item["id"].as_str().expect("item id").to_owned());
    }

    // Полуоткрытый интервал [2 ноября 00:00, 3 ноября 00:00) локального
    // времени: задача 3 ноября 02:30 MSK не должна попадать в выдачу.
    let (status, search) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?due_from=2026-11-02&due_to=2026-11-02",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let found: HashSet<&str> = search["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("item id"))
        .collect();
    for (id, (_, expected)) in ids.iter().zip(&cases) {
        assert_eq!(
            found.contains(id.as_str()),
            *expected,
            "unexpected membership for {id}"
        );
    }

    // Расширение до 3 ноября включает и задачу 02:30 MSK.
    let (status, search) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?due_from=2026-11-02&due_to=2026-11-03",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let found: HashSet<&str> = search["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("item id"))
        .collect();
    assert_eq!(found.len(), 3);
    assert!(found.contains(ids[0].as_str()));
    assert!(found.contains(ids[1].as_str()));
    assert!(found.contains(ids[2].as_str()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_truncates_calendar_instead_of_failing() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    // Четыре ежедневные задачи на горизонте 300 дней дают ~1200 вхождений —
    // больше лимита снапшота.
    let end = (Utc::now() + Duration::days(300)).date_naive().to_string();
    for index in 0..4 {
        let (status, _) = support::request(
            &app,
            Method::POST,
            &format!("/api/v1/lists/{}/items", household.tasks_list_id),
            Some(&token),
            Some(json!({
                "title": format!("Ежедневная {index}"),
                "recurrence": {"freq": "daily"}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    let (status, snapshot) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/snapshot?calendar_end={end}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "календарный лимит не должен ронять весь снапшот"
    );
    let events = snapshot["calendar_events"].as_array().expect("events");
    assert_eq!(events.len(), 1000);
    assert_eq!(snapshot["calendar_truncated"], json!(true));

    // Без calendar_end ответ не содержит календаря, но todo-данные на месте.
    let (status, snapshot) =
        support::request(&app, Method::GET, "/api/v1/snapshot", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        snapshot["calendar_events"]
            .as_array()
            .expect("events")
            .len(),
        0
    );
    assert_eq!(snapshot["calendar_truncated"], json!(false));
    assert_eq!(snapshot["items"].as_array().expect("items").len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recurrence_occurrence_date_is_read_only() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, created) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Вынести мусор",
            "due_date": "2026-11-10",
            "recurrence": {"freq": "weekly", "byweekday": [2]}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create item: {created}");
    assert_eq!(created["recurrence"]["occurrence_date"], json!(null));
    let item_id = created["id"].as_str().expect("item id").to_owned();

    let (status, fetched) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        fetched["recurrence"]["occurrence_date"],
        json!(null),
        "the response exposes the slot as null without a reschedule"
    );

    let (status, patched) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({
            "version": 1,
            "recurrence": {
                "freq": "weekly",
                "byweekday": [2],
                "anchor_date": "2026-11-10",
                "occurrence_date": "2026-11-03"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch item: {patched}");
    assert_eq!(
        patched["recurrence"]["occurrence_date"],
        json!(null),
        "PATCH does not accept the read-only slot"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recurrence_occurrence_time_is_read_only() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, created) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Встреча",
            "due_at": "2026-11-10T06:00:00Z",
            "recurrence": {"freq": "weekly", "byweekday": [2]}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create item: {created}");
    assert_eq!(created["recurrence"]["occurrence_time"], json!(null));
    let item_id = created["id"].as_str().expect("item id").to_owned();

    let (status, fetched) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        fetched["recurrence"]["occurrence_time"],
        json!(null),
        "the response exposes the time slot as null without a reschedule"
    );

    let (status, patched) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({
            "version": 1,
            "recurrence": {
                "freq": "weekly",
                "byweekday": [2],
                "anchor_date": "2026-11-10",
                "occurrence_time": "12:00:00"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch item: {patched}");
    assert_eq!(
        patched["recurrence"]["occurrence_time"],
        json!(null),
        "PATCH does not accept the read-only time slot"
    );

    let mut conn = db.pool.acquire().await.expect("connection");
    let item = items::get(
        &mut conn,
        household.household_id,
        item_id.parse().expect("uuid"),
    )
    .await
    .expect("item");
    let moved_at = Utc
        .with_ymd_and_hms(2026, 11, 12, 9, 0, 0)
        .single()
        .expect("time");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        Due::Timed(moved_at),
        "Europe/Moscow",
        Utc.with_ymd_and_hms(2026, 11, 10, 7, 0, 0)
            .single()
            .expect("time"),
    )
    .await
    .expect("reschedule occurrence");
    drop(conn);

    let (status, fetched) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        fetched["recurrence"]["occurrence_date"],
        json!("2026-11-10")
    );
    assert_eq!(
        fetched["recurrence"]["occurrence_time"],
        json!("09:00:00"),
        "the response exposes the series time"
    );

    let (status, patched) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({
            "version": moved.version,
            "recurrence": fetched["recurrence"].clone()
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch item: {patched}");
    assert_eq!(
        patched["version"],
        json!(moved.version),
        "a repeated rule must not bump the version"
    );
    assert_eq!(
        patched["recurrence"]["occurrence_date"],
        json!("2026-11-10")
    );
    assert_eq!(
        patched["recurrence"]["occurrence_time"],
        json!("09:00:00"),
        "a repeated rule keeps the series time slot"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patch_rule_clears_the_occurrence_slot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);
    let slot = chrono::NaiveDate::from_ymd_opt(2026, 11, 10).expect("date");
    let moved_to = chrono::NaiveDate::from_ymd_opt(2026, 11, 6).expect("date");

    let (status, created) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Проверить почту",
            "due_date": slot,
            "recurrence": {"freq": "weekly", "byweekday": [2]}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create item: {created}");
    let item_id: Uuid = created["id"]
        .as_str()
        .expect("item id")
        .parse()
        .expect("uuid");

    let mut conn = db.pool.acquire().await.expect("connection");
    let item = items::get(&mut conn, household.household_id, item_id)
        .await
        .expect("item");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        Due::AllDay(moved_to),
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("reschedule occurrence");
    assert_eq!(
        moved.recurrence.as_ref().expect("rule").occurrence_date,
        Some(slot)
    );
    drop(conn);

    let (status, patched) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({
            "version": moved.version,
            "recurrence": {
                "freq": "weekly",
                "byweekday": [3],
                "anchor_date": slot
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch rule: {patched}");
    assert_eq!(
        patched["recurrence"]["occurrence_date"],
        json!(null),
        "patching the rule clears the rescheduled slot"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patch_notes_keeps_a_last_day_occurrence_moved_off_the_month_end() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);
    let anchor = chrono::NaiveDate::from_ymd_opt(2026, 1, 31).expect("date");
    let moved_to = chrono::NaiveDate::from_ymd_opt(2026, 2, 7).expect("date");

    let (status, created) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Отчёт за месяц",
            "due_date": anchor,
            "recurrence": {"freq": "monthly", "month_rule": "last_day"}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create item: {created}");
    let item_id: Uuid = created["id"]
        .as_str()
        .expect("item id")
        .parse()
        .expect("uuid");

    let mut conn = db.pool.acquire().await.expect("connection");
    let item = items::get(&mut conn, household.household_id, item_id)
        .await
        .expect("item");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        Due::AllDay(moved_to),
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("reschedule occurrence");
    assert_eq!(moved.due_date, Some(moved_to));
    drop(conn);

    let (status, patched) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({"version": moved.version, "notes": "только заметка"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch notes: {patched}");
    assert_eq!(
        patched["due_date"],
        json!("2026-02-07"),
        "editing notes must not normalize the moved due to the month end"
    );
    assert_eq!(
        patched["recurrence"]["occurrence_date"],
        json!("2026-01-31")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patch_repeating_the_current_due_keeps_the_occurrence_slot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);
    let anchor = chrono::NaiveDate::from_ymd_opt(2026, 11, 3).expect("date");
    let slot = chrono::NaiveDate::from_ymd_opt(2026, 11, 10).expect("date");
    let moved_to = chrono::NaiveDate::from_ymd_opt(2026, 11, 6).expect("date");

    let (status, created) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Проверить почту",
            "due_date": slot,
            "recurrence": {
                "freq": "weekly",
                "byweekday": [2],
                "anchor_date": anchor
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create item: {created}");
    let item_id: Uuid = created["id"]
        .as_str()
        .expect("item id")
        .parse()
        .expect("uuid");

    let mut conn = db.pool.acquire().await.expect("connection");
    let item = items::get(&mut conn, household.household_id, item_id)
        .await
        .expect("item");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        Due::AllDay(moved_to),
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("reschedule occurrence");
    assert_eq!(
        moved.recurrence.as_ref().expect("rule").occurrence_date,
        Some(slot)
    );
    assert_eq!(moved.recurrence.as_ref().expect("rule").anchor_date, anchor);
    drop(conn);

    let (status, patched) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({"version": moved.version, "due_date": moved_to})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch item: {patched}");
    assert_eq!(
        patched["version"],
        json!(moved.version),
        "a repeated due must not bump the version"
    );
    assert_eq!(patched["due_date"], json!(moved_to));
    assert_eq!(
        patched["recurrence"]["occurrence_date"],
        json!(slot),
        "a repeated due keeps the rescheduled slot"
    );
    assert_eq!(
        patched["recurrence"]["anchor_date"],
        json!(anchor),
        "a repeated due does not move the anchor"
    );

    let mut conn = db.pool.acquire().await.expect("connection");
    let current = items::get(&mut conn, household.household_id, item_id)
        .await
        .expect("item");
    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        current.id,
        Some(current.version),
        "Europe/Moscow",
        Utc.with_ymd_and_hms(2026, 11, 6, 12, 0, 0)
            .single()
            .expect("time"),
    )
    .await
    .expect("complete item");
    assert_eq!(
        completed.due_date,
        Some(chrono::NaiveDate::from_ymd_opt(2026, 11, 17).expect("date"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patch_repeating_the_current_rule_keeps_the_occurrence_slot() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);
    let anchor = chrono::NaiveDate::from_ymd_opt(2026, 11, 3).expect("date");
    let slot = chrono::NaiveDate::from_ymd_opt(2026, 11, 10).expect("date");
    let moved_to = chrono::NaiveDate::from_ymd_opt(2026, 11, 6).expect("date");

    let (status, created) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Проверить почту",
            "due_date": slot,
            "recurrence": {
                "freq": "weekly",
                "byweekday": [2],
                "anchor_date": anchor
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create item: {created}");
    let item_id: Uuid = created["id"]
        .as_str()
        .expect("item id")
        .parse()
        .expect("uuid");

    let mut conn = db.pool.acquire().await.expect("connection");
    let item = items::get(&mut conn, household.household_id, item_id)
        .await
        .expect("item");
    let moved = items::reschedule_occurrence(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        Due::AllDay(moved_to),
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("reschedule occurrence");
    drop(conn);

    let (status, fetched) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["recurrence"]["occurrence_date"], json!(slot));

    // Клиент возвращает объект `recurrence` из ответа API без изменений, вместе
    // с полем только для чтения `occurrence_date`.
    let (status, patched) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({
            "version": moved.version,
            "recurrence": fetched["recurrence"].clone()
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch item: {patched}");
    assert_eq!(
        patched["version"],
        json!(moved.version),
        "a repeated rule must not bump the version"
    );
    assert_eq!(patched["due_date"], json!(moved_to));
    assert_eq!(
        patched["recurrence"]["occurrence_date"],
        json!(slot),
        "a repeated rule keeps the rescheduled slot"
    );
    assert_eq!(
        patched["recurrence"]["anchor_date"],
        json!(anchor),
        "a repeated rule does not move the anchor"
    );

    let mut conn = db.pool.acquire().await.expect("connection");
    let current = items::get(&mut conn, household.household_id, item_id)
        .await
        .expect("item");
    let completed = items::complete(
        &mut conn,
        household.household_id,
        &household.owner(),
        current.id,
        Some(current.version),
        "Europe/Moscow",
        Utc.with_ymd_and_hms(2026, 11, 6, 12, 0, 0)
            .single()
            .expect("time"),
    )
    .await
    .expect("complete item");
    assert_eq!(
        completed.due_date,
        Some(chrono::NaiveDate::from_ymd_opt(2026, 11, 17).expect("date"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_characters_are_removed_from_stored_user_text() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, list) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists",
        Some(&token),
        Some(json!({"kind": "checklist", "name": "Дача\u{7} 2"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{list}");
    assert_eq!(list["name"], "Дача 2");
    let list_id = list["id"].as_str().expect("list id").to_owned();

    let (status, item) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{list_id}/items"),
        Some(&token),
        Some(json!({
            "title": "Купить\u{0} молоко\u{1}",
            "notes": "Строка 1\nСтрока 2\u{7}",
            "tags": ["До\u{2}м"],
            "subtasks": [{"title": "Проверить\u{3}"}],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{item}");
    assert_eq!(item["title"], "Купить молоко");
    assert_eq!(item["notes"], "Строка 1\nСтрока 2");
    assert_eq!(item["tags"][0]["name"], "дом");
    assert_eq!(item["subtasks"][0]["title"], "Проверить");
    let item_id = item["id"].as_str().expect("item id").to_owned();

    let (status, updated) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({"version": 1, "title": "Новое\u{0} имя", "notes": "a\u{1}b"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["title"], "Новое имя");
    assert_eq!(updated["notes"], "ab");

    let (status, renamed) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/lists/{list_id}"),
        Some(&token),
        Some(json!({"name": "Дача\u{4} 3"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["name"], "Дача 3");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_arrays_and_invalid_values_are_rejected_without_writes() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let item_count = |pool: sqlx::PgPool, household_id: Uuid| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM items WHERE household_id = $1 AND deleted_at IS NULL",
        )
        .bind(household_id)
        .fetch_one(&pool)
        .await
        .expect("item count")
    };
    let list_count = |pool: sqlx::PgPool, household_id: Uuid| async move {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM lists WHERE household_id = $1")
            .bind(household_id)
            .fetch_one(&pool)
            .await
            .expect("list count")
    };
    let items_before = item_count(db.pool.clone(), household.household_id).await;
    let lists_before = list_count(db.pool.clone(), household.household_id).await;
    let tags_before: i64 = sqlx::query_scalar("SELECT count(*) FROM tags WHERE household_id = $1")
        .bind(household.household_id)
        .fetch_one(&db.pool)
        .await
        .expect("tag count");

    let tags: Vec<String> = (0..1_000).map(|n| format!("tag{n}")).collect();
    let subtasks: Vec<Value> = (0..51)
        .map(|n| json!({"title": format!("шаг {n}")}))
        .collect();
    let cases = [
        (
            format!("/api/v1/lists/{}/items", household.shopping_list_id),
            json!({"title": "Покупка", "tags": tags.clone()}),
        ),
        (
            format!("/api/v1/lists/{}/items", household.tasks_list_id),
            json!({"title": "Задача", "subtasks": subtasks}),
        ),
        (
            format!("/api/v1/lists/{}/items", household.tasks_list_id),
            json!({"title": "Задача", "due_date": "2026-13-45"}),
        ),
        (
            format!("/api/v1/lists/{}/items", household.tasks_list_id),
            json!({"title": "Задача", "priority": "critical"}),
        ),
        (
            format!("/api/v1/lists/{}/items", household.shopping_list_id),
            json!({"title": "Покупка", "quantity": 10_000}),
        ),
        (
            "/api/v1/lists".to_owned(),
            json!({"kind": "books", "name": "Новый список"}),
        ),
    ];

    for (uri, body) in cases {
        let (status, response) =
            support::request(&app, Method::POST, &uri, Some(&token), Some(body.clone())).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body} must be rejected, got {status}: {response}"
        );
    }

    assert_eq!(
        item_count(db.pool.clone(), household.household_id).await,
        items_before,
        "a rejected request must not create an item"
    );
    assert_eq!(
        list_count(db.pool.clone(), household.household_id).await,
        lists_before,
        "a rejected request must not create a list"
    );
    let tags_after: i64 = sqlx::query_scalar("SELECT count(*) FROM tags WHERE household_id = $1")
        .bind(household.household_id)
        .fetch_one(&db.pool)
        .await
        .expect("tag count");
    assert_eq!(
        tags_after, tags_before,
        "a rejected request must not create a tag"
    );

    // PATCH проверяется отдельно: замена тегов и срока не должна применяться
    // частично, а версия элемента остаётся прежней.
    let (status, base) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({"title": "Эталон", "tags": ["дом"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{base}");
    let item_id = base["id"].as_str().expect("item id").to_owned();
    let item_uri = format!("/api/v1/items/{item_id}");

    let (status, response) = support::request(
        &app,
        Method::PATCH,
        &item_uri,
        Some(&token),
        Some(json!({"version": 1, "tags": tags})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "oversized tags must be rejected: {response}"
    );

    let (status, response) = support::request(
        &app,
        Method::PATCH,
        &item_uri,
        Some(&token),
        Some(json!({"version": 1, "due_date": "2026-13-45"})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "an invalid date must be rejected: {response}"
    );

    let (status, item) = support::request(&app, Method::GET, &item_uri, Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{item}");
    assert_eq!(item["version"], 1);
    assert_eq!(item["title"], "Эталон");
    assert_eq!(item["due_date"], Value::Null);
    assert_eq!(item["tags"].as_array().expect("tags").len(), 1);
    assert_eq!(item["tags"][0]["name"], "дом");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_over_http_treats_sql_as_text_and_returns_200() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let app = support::app(&db.pool);
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, "Обычная задача"),
    )
    .await;

    let (status, body) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?q=%27%3B%20DROP%20TABLE%20items%3B%20--",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().expect("items").len(), 0);

    let (status, body) = support::request(
        &app,
        Method::GET,
        "/api/v1/search?q=%25",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().expect("items").len(), 0);

    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("items table must still exist");
    assert_eq!(count, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn patch_rejects_event_ends_that_the_database_would_reject() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, event) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.events_list_id),
        Some(&token),
        Some(json!({"title": "Маникюр", "due_at": "2026-11-11T14:00:00Z"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create event: {event}");
    let event_id = event["id"].as_str().expect("event id").to_owned();
    let event_uri = format!("/api/v1/items/{event_id}");

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &event_uri,
        Some(&token),
        Some(json!({"version": 1, "end_at": "2026-11-11T13:00:00Z"})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "end before start: {body}"
    );
    assert_eq!(body["error"]["code"], "validation_error");

    // Конец без начала: база отклонила бы это ограничением `end_at`.
    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &event_uri,
        Some(&token),
        Some(json!({
            "version": 1,
            "due_at": null,
            "end_at": "2026-11-11T15:00:00Z"
        })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "end without start: {body}"
    );
    assert_eq!(body["error"]["code"], "validation_error");

    // Событие без конца не может остаться без начала: правило проверяет
    // домен, а не ограничение базы.
    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &event_uri,
        Some(&token),
        Some(json!({"version": 1, "due_at": null})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "clear start of an event without end: {body}"
    );
    assert_eq!(body["error"]["code"], "validation_error");

    let (status, task) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({"title": "Задача", "due_date": "2026-11-11"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create task: {task}");
    let task_id = task["id"].as_str().expect("task id").to_owned();

    // Конец у задачи: ограничение базы о нём ничего не знает, проверяет домен.
    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{task_id}"),
        Some(&token),
        Some(json!({"version": 1, "end_date": "2026-11-12"})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "end for a task: {body}"
    );
    assert_eq!(body["error"]["code"], "validation_error");

    let (status, fetched) =
        support::request(&app, Method::GET, &event_uri, Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(
        fetched["version"], 1,
        "a rejected patch must not change the event"
    );
    assert_eq!(fetched["end_at"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_are_created_and_patched_with_their_end() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);
    let events_uri = format!("/api/v1/lists/{}/items", household.events_list_id);

    let (status, timed) = support::request(
        &app,
        Method::POST,
        &events_uri,
        Some(&token),
        Some(json!({
            "title": "Маникюр",
            "due_at": "2026-11-11T14:00:00Z",
            "end_at": "2026-11-11T15:30:00Z"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "timed event: {timed}");
    assert_eq!(timed["due_at"], "2026-11-11T14:00:00Z");
    assert_eq!(timed["end_at"], "2026-11-11T15:30:00Z");
    assert_eq!(timed["end_date"], Value::Null);
    let timed_id = timed["id"].as_str().expect("timed event id").to_owned();

    let (status, all_day) = support::request(
        &app,
        Method::POST,
        &events_uri,
        Some(&token),
        Some(json!({
            "title": "Отпуск",
            "due_date": "2027-03-05",
            "end_date": "2027-03-10"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "all-day event: {all_day}");
    assert_eq!(all_day["due_date"], "2027-03-05");
    assert_eq!(all_day["end_date"], "2027-03-10");
    assert_eq!(all_day["end_at"], Value::Null);

    // PATCH принимает конец через `ItemPatch` и отдаёт его в ответе.
    let (status, patched) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{timed_id}"),
        Some(&token),
        Some(json!({"version": 1, "end_at": "2026-11-11T16:00:00Z"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "patch end: {patched}");
    assert_eq!(patched["end_at"], "2026-11-11T16:00:00Z");
    assert_eq!(patched["due_at"], "2026-11-11T14:00:00Z");

    let (status, fetched) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{timed_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["end_at"], "2026-11-11T16:00:00Z");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_creation_and_completion_errors_are_422() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);
    let events_uri = format!("/api/v1/lists/{}/items", household.events_list_id);
    let tasks_uri = format!("/api/v1/lists/{}/items", household.tasks_list_id);

    let cases = [
        (events_uri.clone(), json!({"title": "Без начала"})),
        (
            tasks_uri,
            json!({
                "title": "Задача с концом",
                "due_date": "2026-11-11",
                "end_date": "2026-11-12"
            }),
        ),
        (
            events_uri.clone(),
            json!({
                "title": "Событие с подзадачами",
                "due_at": "2026-11-11T14:00:00Z",
                "subtasks": [{"title": "Купить лак"}]
            }),
        ),
    ];
    for (uri, body) in cases {
        let (status, response) =
            support::request(&app, Method::POST, &uri, Some(&token), Some(body.clone())).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body} must be rejected: {response}"
        );
        assert_eq!(response["error"]["code"], "validation_error");
    }

    let (status, event) = support::request(
        &app,
        Method::POST,
        &events_uri,
        Some(&token),
        Some(json!({
            "title": "Маникюр",
            "due_at": "2026-11-11T14:00:00Z",
            "end_at": "2026-11-11T15:30:00Z"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{event}");
    let event_id = event["id"].as_str().expect("event id").to_owned();

    let (status, body) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{event_id}/complete"),
        Some(&token),
        Some(json!({"version": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    let (status, fetched) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{event_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["status"], "open");
    assert_eq!(fetched["version"], 1);
    assert_eq!(fetched["end_at"], "2026-11-11T15:30:00Z");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_lists_accepts_events_and_enforces_the_list_limit() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, school) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists",
        Some(&token),
        Some(json!({"kind": "events", "name": "Школа"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "events list: {school}");
    assert_eq!(school["kind"], "events");

    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists",
        Some(&token),
        Some(json!({"kind": "tasks", "name": "Ещё задачи"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    // Три списка по умолчанию и «Школа» уже есть: добавляем ещё 16 до лимита.
    for n in 0..16 {
        let (status, body) = support::request(
            &app,
            Method::POST,
            "/api/v1/lists",
            Some(&token),
            Some(json!({"kind": "checklist", "name": format!("Список {n}")})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "list {n}: {body}");
    }

    let (checklist_status, checklist_body) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists",
        Some(&token),
        Some(json!({"kind": "checklist", "name": "Сверх лимита"})),
    )
    .await;
    assert_eq!(
        checklist_status,
        StatusCode::CONFLICT,
        "checklist over the limit: {checklist_body}"
    );

    let (events_status, events_body) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists",
        Some(&token),
        Some(json!({"kind": "events", "name": "Второй календарь"})),
    )
    .await;
    assert_eq!(
        events_status, checklist_status,
        "events over the limit must use the same status as other kinds: {events_body}"
    );
    assert_eq!(events_body["error"]["code"], "conflict");

    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM lists WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("list count");
    assert_eq!(count, 20);
}

async fn raw_request(
    app: &axum::Router,
    method: Method,
    uri: &str,
    token: &str,
    content_type: Option<&str>,
    body: &str,
) -> (StatusCode, Value) {
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    if let Some(content_type) = content_type {
        builder = builder.header("content-type", content_type);
    }
    let request = builder
        .body(Body::from(body.to_owned()))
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
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, json)
}

async fn latest_item_event(pool: &sqlx::PgPool, item_id: Uuid) -> (String, Option<Uuid>, String) {
    sqlx::query_as(
        "SELECT event_type::text, actor_user_id, actor_type::text
         FROM item_events
         WHERE item_id = $1
         ORDER BY created_at DESC, id DESC
         LIMIT 1",
    )
    .bind(item_id)
    .fetch_one(pool)
    .await
    .expect("latest item event")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item_mutations_attribute_actor_and_preserve_item_source() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);
    let actor_id = household.member_id;

    // 1. POST /lists/{id}/items с source=ha_voice и actor_user_id=A
    let (status, voice_item) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Голосовая задача",
            "source": "ha_voice",
            "actor_user_id": actor_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "voice create: {voice_item}");
    let voice_item_id =
        Uuid::parse_str(voice_item["id"].as_str().expect("voice item id")).expect("uuid");
    assert_eq!(voice_item["source"], "ha_voice");
    assert_eq!(voice_item["created_by_user_id"], actor_id.to_string());
    let (event_type, event_actor, actor_type) = latest_item_event(&db.pool, voice_item_id).await;
    assert_eq!(event_type, "created");
    assert_eq!(event_actor, Some(actor_id));
    assert_eq!(actor_type, "voice");

    // 2. Задача с source=api: последующие мутации с source=ha_voice не меняют items.source
    let (status, api_item) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({ "title": "API задача" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "api create: {api_item}");
    let item_id = Uuid::parse_str(api_item["id"].as_str().expect("item id")).expect("uuid");
    assert_eq!(api_item["source"], "api");

    // PATCH /items/{id}
    let (status, patched) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({
            "version": 1,
            "title": "Обновлённая задача",
            "source": "ha_voice",
            "actor_user_id": actor_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "voice patch: {patched}");
    assert_eq!(patched["source"], "api");
    let (event_type, event_actor, actor_type) = latest_item_event(&db.pool, item_id).await;
    assert_eq!(event_type, "updated");
    assert_eq!(event_actor, Some(actor_id));
    assert_eq!(actor_type, "voice");

    // POST /items/{id}/complete с source=ha_voice и actor_user_id=A
    let (status, completed) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{item_id}/complete"),
        Some(&token),
        Some(json!({
            "source": "ha_voice",
            "actor_user_id": actor_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "voice complete: {completed}");
    assert_eq!(completed["source"], "api");
    assert_eq!(completed["completed_by_user_id"], actor_id.to_string());
    let (event_type, event_actor, actor_type) = latest_item_event(&db.pool, item_id).await;
    assert_eq!(event_type, "completed");
    assert_eq!(event_actor, Some(actor_id));
    assert_eq!(actor_type, "voice");

    // POST /items/{id}/reopen с source=ha_voice и actor_user_id=A
    let (status, reopened) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{item_id}/reopen"),
        Some(&token),
        Some(json!({
            "source": "ha_voice",
            "actor_user_id": actor_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "voice reopen: {reopened}");
    assert_eq!(reopened["source"], "api");
    let (event_type, event_actor, actor_type) = latest_item_event(&db.pool, item_id).await;
    assert_eq!(event_type, "reopened");
    assert_eq!(event_actor, Some(actor_id));
    assert_eq!(actor_type, "voice");

    // POST /items/{id}/complete с {"source": "ha_voice"} без actor_user_id
    let (status, anon_completed) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{item_id}/complete"),
        Some(&token),
        Some(json!({ "source": "ha_voice" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "anon voice complete: {anon_completed}"
    );
    assert_eq!(anon_completed["source"], "api");
    assert!(anon_completed["completed_by_user_id"].is_null());
    let (event_type, event_actor, actor_type) = latest_item_event(&db.pool, item_id).await;
    assert_eq!(event_type, "completed");
    assert_eq!(event_actor, None);
    assert_eq!(actor_type, "voice");

    // POST /items/{id}/undo с source=ha_voice и actor_user_id=A
    let (status, undone) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/items/{item_id}/undo"),
        Some(&token),
        Some(json!({
            "source": "ha_voice",
            "actor_user_id": actor_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "voice undo: {undone}");
    assert_eq!(undone["source"], "api");
    let (event_type, event_actor, actor_type) = latest_item_event(&db.pool, item_id).await;
    assert_eq!(event_type, "reopened");
    assert_eq!(event_actor, Some(actor_id));
    assert_eq!(actor_type, "voice");

    // DELETE /items/{id} с source=ha_voice и actor_user_id=A
    let (status, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        Some(json!({
            "source": "ha_voice",
            "actor_user_id": actor_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let stored_source: String = sqlx::query_scalar("SELECT source::text FROM items WHERE id = $1")
        .bind(item_id)
        .fetch_one(&db.pool)
        .await
        .expect("stored source");
    assert_eq!(stored_source, "api");
    let (event_type, event_actor, actor_type) = latest_item_event(&db.pool, item_id).await;
    assert_eq!(event_type, "deleted");
    assert_eq!(event_actor, Some(actor_id));
    assert_eq!(actor_type, "voice");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item_lifecycle_mutations_accept_empty_body_with_or_without_json_content_type() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    for content_type in [None, Some("application/json")] {
        let (status, created) = support::request(
            &app,
            Method::POST,
            &format!("/api/v1/lists/{}/items", household.tasks_list_id),
            Some(&token),
            Some(json!({ "title": "Пустое тело" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let item_id = Uuid::parse_str(created["id"].as_str().expect("item id")).expect("uuid");

        let (status, body) = raw_request(
            &app,
            Method::POST,
            &format!("/api/v1/items/{item_id}/complete"),
            &token,
            content_type,
            "",
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "complete ct={content_type:?}: {body}"
        );
        let (event_type, actor, actor_type) = latest_item_event(&db.pool, item_id).await;
        assert_eq!(event_type, "completed");
        assert_eq!(actor, None);
        assert_eq!(actor_type, "home_assistant");

        let (status, body) = raw_request(
            &app,
            Method::POST,
            &format!("/api/v1/items/{item_id}/reopen"),
            &token,
            content_type,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "reopen ct={content_type:?}: {body}");
        let (event_type, actor, actor_type) = latest_item_event(&db.pool, item_id).await;
        assert_eq!(event_type, "reopened");
        assert_eq!(actor, None);
        assert_eq!(actor_type, "home_assistant");

        let (status, body) = raw_request(
            &app,
            Method::POST,
            &format!("/api/v1/items/{item_id}/undo"),
            &token,
            content_type,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "undo ct={content_type:?}: {body}");
        let (event_type, actor, actor_type) = latest_item_event(&db.pool, item_id).await;
        assert_eq!(event_type, "completed");
        assert_eq!(actor, None);
        assert_eq!(actor_type, "home_assistant");

        let (status, body) = raw_request(
            &app,
            Method::DELETE,
            &format!("/api/v1/items/{item_id}"),
            &token,
            content_type,
            "",
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "delete ct={content_type:?}: {body}"
        );
        let (event_type, actor, actor_type) = latest_item_event(&db.pool, item_id).await;
        assert_eq!(event_type, "deleted");
        assert_eq!(actor, None);
        assert_eq!(actor_type, "home_assistant");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item_lifecycle_mutations_reject_bad_content_type_and_invalid_json() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, created) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({ "title": "Проверка тела" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let item_id = Uuid::parse_str(created["id"].as_str().expect("item id")).expect("uuid");

    let valid_payload = json!({ "actor_user_id": household.owner_id }).to_string();
    let endpoints = [
        (Method::POST, format!("/api/v1/items/{item_id}/complete")),
        (Method::POST, format!("/api/v1/items/{item_id}/reopen")),
        (Method::POST, format!("/api/v1/items/{item_id}/undo")),
        (Method::DELETE, format!("/api/v1/items/{item_id}")),
    ];

    for (method, uri) in &endpoints {
        // Непустое тело без Content-Type -> 415 в JSON-конверте
        let (status, body) =
            raw_request(&app, method.clone(), uri, &token, None, &valid_payload).await;
        assert_eq!(
            status,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "{method} {uri} missing content-type: {body}"
        );
        assert_eq!(body["error"]["code"], "unsupported_media_type");
        assert!(body["error"]["request_id"].is_string());

        // Битый JSON и невалидный UUID -> 422 в JSON-конверте
        for payload in ["{not json", r#"{"actor_user_id":"not-a-uuid"}"#] {
            let (status, body) = raw_request(
                &app,
                method.clone(),
                uri,
                &token,
                Some("application/json"),
                payload,
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{method} {uri} payload={payload}: {body}"
            );
            assert_eq!(body["error"]["code"], "validation_error");
            assert!(body["error"]["request_id"].is_string());
        }
    }

    // Элемент не изменился ни одним из отклонённых запросов
    let (status, fetched) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["version"], 1);
    assert_eq!(fetched["status"], "open");
    assert!(fetched["deleted_at"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item_mutations_reject_invalid_actor_user_id_before_lookup() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    sqlx::query("UPDATE users SET deleted_at = now() WHERE id = $1")
        .bind(household.member_id)
        .execute(&db.pool)
        .await
        .expect("soft-delete member");

    let (status, created) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({ "title": "Неизменная задача" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let item_id = Uuid::parse_str(created["id"].as_str().expect("item id")).expect("uuid");
    let missing_id = Uuid::now_v7();

    for bad_actor in [foreign.owner_id, household.member_id, Uuid::now_v7()] {
        let cases = [
            (
                Method::POST,
                format!("/api/v1/lists/{}/items", household.tasks_list_id),
                json!({ "title": "Не создастся", "actor_user_id": bad_actor }),
            ),
            (
                Method::POST,
                format!("/api/v1/lists/{missing_id}/items"),
                json!({ "title": "Не создастся", "actor_user_id": bad_actor }),
            ),
            (
                Method::PATCH,
                format!("/api/v1/items/{item_id}"),
                json!({ "version": 1, "title": "Не обновится", "actor_user_id": bad_actor }),
            ),
            (
                Method::PATCH,
                format!("/api/v1/items/{missing_id}"),
                json!({ "version": 1, "title": "Нет", "actor_user_id": bad_actor }),
            ),
            (
                Method::POST,
                format!("/api/v1/items/{item_id}/complete"),
                json!({ "actor_user_id": bad_actor }),
            ),
            (
                Method::POST,
                format!("/api/v1/items/{missing_id}/complete"),
                json!({ "actor_user_id": bad_actor }),
            ),
            (
                Method::POST,
                format!("/api/v1/items/{item_id}/reopen"),
                json!({ "actor_user_id": bad_actor }),
            ),
            (
                Method::POST,
                format!("/api/v1/items/{missing_id}/reopen"),
                json!({ "actor_user_id": bad_actor }),
            ),
            (
                Method::POST,
                format!("/api/v1/items/{item_id}/undo"),
                json!({ "actor_user_id": bad_actor }),
            ),
            (
                Method::POST,
                format!("/api/v1/items/{missing_id}/undo"),
                json!({ "actor_user_id": bad_actor }),
            ),
            (
                Method::DELETE,
                format!("/api/v1/items/{item_id}"),
                json!({ "actor_user_id": bad_actor }),
            ),
            (
                Method::DELETE,
                format!("/api/v1/items/{missing_id}"),
                json!({ "actor_user_id": bad_actor }),
            ),
        ];

        for (method, uri, payload) in cases {
            let (status, body) =
                support::request(&app, method.clone(), &uri, Some(&token), Some(payload)).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{method} {uri} actor={bad_actor}: {body}"
            );
            assert_eq!(body["error"]["code"], "validation_error");
        }
    }

    let (status, fetched) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/items/{item_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["title"], "Неизменная задача");
    assert_eq!(fetched["version"], 1);
    assert_eq!(fetched["status"], "open");
    assert!(fetched["deleted_at"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_mine_for_filters_personal_and_shared_tasks_and_validates_member() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let (status, own_task) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Личная задача A",
            "assignee_user_id": household.owner_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{own_task}");
    let own_task_id = own_task["id"].as_str().expect("own task id").to_owned();

    let (status, shared_task) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({ "title": "Общая задача" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{shared_task}");
    let shared_task_id = shared_task["id"]
        .as_str()
        .expect("shared task id")
        .to_owned();

    let (status, other_task) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Задача участника B",
            "assignee_user_id": household.member_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{other_task}");

    let (status, shopping) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.shopping_list_id),
        Some(&token),
        Some(json!({
            "title": "Молоко для A",
            "assignee_user_id": household.owner_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{shopping}");

    let (status, event) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.events_list_id),
        Some(&token),
        Some(json!({
            "title": "Событие для A",
            "due_date": "2026-11-20",
            "assignee_user_id": household.owner_id,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{event}");

    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?mine_for={}", household.owner_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: HashSet<String> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("item id").to_owned())
        .collect();
    assert_eq!(
        ids,
        HashSet::from([own_task_id, shared_task_id]),
        "mine_for must include only personal and shared tasks from non-archived tasks lists: {body}"
    );

    // Одновременная передача mine_for и assignee_user_id -> 422
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!(
            "/api/v1/search?mine_for={}&assignee_user_id={}",
            household.owner_id, household.owner_id
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    // Удалённый участник, чужой участник, несуществующий UUID, не-UUID -> 422
    sqlx::query("UPDATE users SET deleted_at = now() WHERE id = $1")
        .bind(household.member_id)
        .execute(&db.pool)
        .await
        .expect("soft-delete member");

    for bad in [
        foreign.owner_id.to_string(),
        household.member_id.to_string(),
        Uuid::now_v7().to_string(),
        "not-a-uuid".to_owned(),
    ] {
        let (status, body) = support::request(
            &app,
            Method::GET,
            &format!("/api/v1/search?mine_for={bad}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "mine_for={bad}: {body}"
        );
        assert_eq!(body["error"]["code"], "validation_error");
    }

    // Архивный список tasks не попадает в mine_for
    sqlx::query("UPDATE lists SET is_default = false, is_archived = true WHERE id = $1")
        .bind(household.tasks_list_id)
        .execute(&db.pool)
        .await
        .expect("archive tasks list");
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/search?mine_for={}", household.owner_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["items"].as_array().expect("items").is_empty(),
        "archived tasks list must be excluded from mine_for: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_categories_and_stores_crud_and_order_contract() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let read_token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let foreign_token =
        support::issue_token(&db.pool, foreign.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    // GET /shopping/categories возвращает 11 стартовых отделов.
    let (status, initial) = support::request(
        &app,
        Method::GET,
        "/api/v1/shopping/categories",
        Some(&read_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{initial}");
    let initial_cats = initial["categories"].as_array().expect("categories");
    assert_eq!(initial_cats.len(), 11);

    // POST /shopping/categories: создание, дубликат (409), пустое / >64 / неизвестное поле (422).
    let (status, created_cat) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/categories",
        Some(&token),
        Some(json!({"name": "Зоотовары"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created_cat}");
    let cat_id = created_cat["id"].as_str().expect("cat id").to_owned();
    assert_eq!(created_cat["name"], "Зоотовары");
    assert_eq!(created_cat["position"], 11);

    let (status, dup) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/categories",
        Some(&token),
        Some(json!({"name": "зоотовары"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{dup}");
    assert_eq!(dup["error"]["code"], "conflict");

    for bad_body in [
        json!({"name": "   "}),
        json!({"name": "а".repeat(65)}),
        json!({"name": "Новый", "extra": 1}),
    ] {
        let (status, body) = support::request(
            &app,
            Method::POST,
            "/api/v1/shopping/categories",
            Some(&token),
            Some(bad_body),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], "validation_error");
    }

    // PATCH /shopping/categories/{id}: переименование, чужой household (404), невалидный UUID (422), дубликат (409).
    let (status, renamed_cat) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/shopping/categories/{cat_id}"),
        Some(&token),
        Some(json!({"name": "Товары для животных"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renamed_cat}");
    assert_eq!(renamed_cat["name"], "Товары для животных");

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/shopping/categories/{cat_id}"),
        Some(&foreign_token),
        Some(json!({"name": "Чужое"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        "/api/v1/shopping/categories/not-a-uuid",
        Some(&token),
        Some(json!({"name": "Тест"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/shopping/categories/{cat_id}"),
        Some(&token),
        Some(json!({"name": "Овощи и фрукты"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // PUT /shopping/categories/order: полный обратный порядок (200), дубликат / неполный / чужой / неизвестное поле (422).
    let (status, all_cats_resp) = support::request(
        &app,
        Method::GET,
        "/api/v1/shopping/categories",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut all_ids: Vec<String> = all_cats_resp["categories"]
        .as_array()
        .expect("categories")
        .iter()
        .map(|c| c["id"].as_str().expect("id").to_owned())
        .collect();
    all_ids.reverse();

    let (status, reordered) = support::request(
        &app,
        Method::PUT,
        "/api/v1/shopping/categories/order",
        Some(&token),
        Some(json!({"category_ids": all_ids})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reordered}");
    let reordered_ids: Vec<String> = reordered["categories"]
        .as_array()
        .expect("categories")
        .iter()
        .map(|c| c["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(reordered_ids, all_ids);

    // Неполный набор, дубликат и чужой ID -> 422.
    let (status, foreign_cats) = support::request(
        &app,
        Method::GET,
        "/api/v1/shopping/categories",
        Some(&foreign_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let foreign_cat_id = foreign_cats["categories"][0]["id"]
        .as_str()
        .expect("foreign cat id")
        .to_owned();

    let mut with_dup = all_ids.clone();
    with_dup[0] = with_dup[1].clone();
    let mut with_foreign = all_ids.clone();
    with_foreign[0] = foreign_cat_id.clone();

    for bad_order in [
        json!({"category_ids": &all_ids[1..]}),
        json!({"category_ids": with_dup}),
        json!({"category_ids": with_foreign}),
        json!({"category_ids": all_ids, "extra": true}),
    ] {
        let (status, body) = support::request(
            &app,
            Method::PUT,
            "/api/v1/shopping/categories/order",
            Some(&token),
            Some(bad_order),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], "validation_error");
    }

    // Магазины: CRUD + PUT /shopping/stores/{id}/order.
    let (status, empty_stores) = support::request(
        &app,
        Method::GET,
        "/api/v1/shopping/stores",
        Some(&read_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{empty_stores}");
    assert!(
        empty_stores["stores"]
            .as_array()
            .expect("stores")
            .is_empty()
    );

    let (status, store) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/stores",
        Some(&token),
        Some(json!({"name": "Пятёрочка"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{store}");
    let store_id = store["id"].as_str().expect("store id").to_owned();
    assert_eq!(store["name"], "Пятёрочка");
    assert_eq!(store["category_ids"], json!([]));

    let (status, dup_store) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/stores",
        Some(&token),
        Some(json!({"name": "пятёрочка"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{dup_store}");

    let (status, bad_store) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/stores",
        Some(&token),
        Some(json!({"name": "Лента", "extra": true})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad_store}");

    let (status, renamed_store) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/shopping/stores/{store_id}"),
        Some(&token),
        Some(json!({"name": "Пятёрочка у дома"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renamed_store}");
    assert_eq!(renamed_store["name"], "Пятёрочка у дома");

    // PUT /shopping/stores/{id}/order: частичный порядок, затем сброс [].
    let partial_order = vec![all_ids[2].clone(), all_ids[0].clone()];
    let (status, ordered_store) = support::request(
        &app,
        Method::PUT,
        &format!("/api/v1/shopping/stores/{store_id}/order"),
        Some(&token),
        Some(json!({"category_ids": partial_order})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ordered_store}");
    assert_eq!(ordered_store["category_ids"], json!(partial_order));

    // Чужой магазин -> 404; дубликат или чужая категория -> 422; невалидный UUID -> 422.
    let (status, _) = support::request(
        &app,
        Method::PUT,
        &format!("/api/v1/shopping/stores/{store_id}/order"),
        Some(&foreign_token),
        Some(json!({"category_ids": []})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    for bad_store_order in [
        json!({"category_ids": [all_ids[0], all_ids[0]]}),
        json!({"category_ids": [foreign_cat_id]}),
        json!({"category_ids": [], "unknown": 1}),
    ] {
        let (status, body) = support::request(
            &app,
            Method::PUT,
            &format!("/api/v1/shopping/stores/{store_id}/order"),
            Some(&token),
            Some(bad_store_order),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    let (status, body) = support::request(
        &app,
        Method::PUT,
        "/api/v1/shopping/stores/not-a-uuid/order",
        Some(&token),
        Some(json!({"category_ids": []})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Сброс порядка через category_ids: [].
    let (status, reset_store) = support::request(
        &app,
        Method::PUT,
        &format!("/api/v1/shopping/stores/{store_id}/order"),
        Some(&token),
        Some(json!({"category_ids": []})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reset_store}");
    assert_eq!(reset_store["category_ids"], json!([]));

    // DELETE магазина и категории -> 204, повторно -> 404, невалидный UUID -> 422.
    let (status, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/shopping/stores/{store_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/shopping/stores/{store_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = support::request(
        &app,
        Method::DELETE,
        "/api/v1/shopping/stores/not-a-uuid",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/shopping/categories/{cat_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/shopping/categories/{cat_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_items_sort_and_category_id_contract() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let foreign_token =
        support::issue_token(&db.pool, foreign.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    // Находим 2 стартовых отдела: Молочное (pos 1) и Хлеб (pos 3).
    let (status, cats) = support::request(
        &app,
        Method::GET,
        "/api/v1/shopping/categories",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cats = cats["categories"].as_array().expect("categories");
    let dairy_id = cats
        .iter()
        .find(|c| c["name"] == "Молочное и яйца")
        .expect("dairy")["id"]
        .as_str()
        .expect("id")
        .to_owned();
    let bakery_id = cats
        .iter()
        .find(|c| c["name"] == "Хлеб и выпечка")
        .expect("bakery")["id"]
        .as_str()
        .expect("id")
        .to_owned();

    // Создаём магазин с обратным порядком [Хлеб, Молочное].
    let (status, store) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/stores",
        Some(&token),
        Some(json!({"name": "Пятёрочка"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let store_id = store["id"].as_str().expect("store id").to_owned();

    let (status, _) = support::request(
        &app,
        Method::PUT,
        &format!("/api/v1/shopping/stores/{store_id}/order"),
        Some(&token),
        Some(json!({"category_ids": [&bakery_id, &dairy_id]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Чужой магазин для проверки 404.
    let (status, foreign_store) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/stores",
        Some(&foreign_token),
        Some(json!({"name": "Чужой магазин"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let foreign_store_id = foreign_store["id"].as_str().expect("id").to_owned();

    // POST с неизвестным полем в CreateItemRequest по-прежнему допустим (обратная совместимость),
    // category_id = Value обучает память, category_id = null отключает автокатегоризацию.
    let (status, bread) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.shopping_list_id),
        Some(&token),
        Some(json!({
            "title": "Хлеб",
            "category_id": bakery_id,
            "unknown_client_field": "ignored"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{bread}");
    assert_eq!(bread["category_id"], bakery_id);

    let (status, milk) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.shopping_list_id),
        Some(&token),
        Some(json!({
            "title": "Молоко",
            "category_id": dairy_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{milk}");
    assert_eq!(milk["category_id"], dairy_id);

    // Повторное «молоко» без category_id (Missing) -> автокатегоризация из памяти.
    let (status, milk_auto) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.shopping_list_id),
        Some(&token),
        Some(json!({"title": "молоко"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{milk_auto}");
    assert_eq!(milk_auto["category_id"], dairy_id);

    // Явный null при создании отключает автокатегоризацию.
    let (status, sponges) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.shopping_list_id),
        Some(&token),
        Some(json!({"title": "молоко", "category_id": null})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{sponges}");
    assert!(sponges["category_id"].is_null());

    // PATCH с неизвестным полем допустим; снятие category_id = null работает.
    let milk_auto_id = milk_auto["id"].as_str().expect("id").to_owned();
    let (status, patched) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{milk_auto_id}"),
        Some(&token),
        Some(json!({
            "version": 1,
            "title": "Губки",
            "category_id": null,
            "unknown_client_field": 123
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert!(patched["category_id"].is_null());

    // Удалим лишний «молоко» (sponges), чтобы остались: Хлеб (bakery), Молоко (dairy), Губки (None).
    let sponges_id = sponges["id"].as_str().expect("id").to_owned();
    let (status, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/items/{sponges_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // GET /lists/{id}/items: дефолт = sort=default (порядок создания: Хлеб, Молоко, Губки).
    let (status, default_list) = support::request(
        &app,
        Method::GET,
        &format!(
            "/api/v1/lists/{}/items?unknown_param=1",
            household.shopping_list_id
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{default_list}");
    let default_titles: Vec<&str> = default_list["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|i| i["title"].as_str().expect("title"))
        .collect();
    assert_eq!(default_titles, vec!["Хлеб", "Молоко", "Губки"]);

    // sort=category: Молочное (pos 1) -> Хлеб (pos 3) -> Губки (без категории).
    let (status, cat_list) = support::request(
        &app,
        Method::GET,
        &format!(
            "/api/v1/lists/{}/items?sort=category",
            household.shopping_list_id
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cat_list}");
    let cat_titles: Vec<&str> = cat_list["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|i| i["title"].as_str().expect("title"))
        .collect();
    assert_eq!(cat_titles, vec!["Молоко", "Хлеб", "Губки"]);

    // sort=store&store_id=...: Хлеб -> Молоко -> Губки.
    let (status, store_list) = support::request(
        &app,
        Method::GET,
        &format!(
            "/api/v1/lists/{}/items?sort=store&store_id={store_id}",
            household.shopping_list_id
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{store_list}");
    let store_titles: Vec<&str> = store_list["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|i| i["title"].as_str().expect("title"))
        .collect();
    assert_eq!(store_titles, vec!["Хлеб", "Молоко", "Губки"]);

    // Невалидные query/path параметры -> 422 JSON.
    for uri in [
        "/api/v1/lists/not-a-uuid/items".to_owned(),
        format!(
            "/api/v1/lists/{}/items?sort=weird",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=store",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=category&store_id={store_id}",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=default&store_id={store_id}",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?store_id={store_id}",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=store&store_id=not-a-uuid",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=category&sort=default",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=store&store_id={store_id}&store_id={store_id}",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=category",
            household.tasks_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=store&store_id={store_id}",
            household.tasks_list_id
        ),
    ] {
        let (status, body) = support::request(&app, Method::GET, &uri, Some(&token), None).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "expected 422 for {uri}: {body}"
        );
        assert_eq!(body["error"]["code"], "validation_error");
    }

    // Чужой или несуществующий store_id -> 404.
    for missing_store in [foreign_store_id, Uuid::now_v7().to_string()] {
        let (status, body) = support::request(
            &app,
            Method::GET,
            &format!(
                "/api/v1/lists/{}/items?sort=store&store_id={missing_store}",
                household.shopping_list_id
            ),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"]["code"], "not_found");
    }

    // Невалидный UUID в path для POST /lists/{id}/items и PATCH /items/{id} -> 422 JSON.
    let (status, body) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists/not-a-uuid/items",
        Some(&token),
        Some(json!({"title": "Тест"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        "/api/v1/items/not-a-uuid",
        Some(&token),
        Some(json!({"version": 1, "title": "Тест"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn member_notifications_get_and_patch_contract() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let app = support::app(&db.pool);
    let read_token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let write_token = support::issue_token(&db.pool, household.household_id, &["ha:write"]).await;
    let rw_token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;

    // GET: 403 при отсутствии ha:read до 422 по кривому UUID.
    let (status, body) = support::request(
        &app,
        Method::GET,
        "/api/v1/members/not-a-uuid/notifications",
        Some(&write_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "forbidden");

    // GET: 422 на не-UUID.
    let (status, body) = support::request(
        &app,
        Method::GET,
        "/api/v1/members/not-a-uuid/notifications",
        Some(&read_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    // Мягко удалённый участник для проверки 404.
    let deleted_member_id = Uuid::now_v7();
    let deleted_tg = support::next_telegram_id();
    sqlx::query(
        "INSERT INTO users (
             id, household_id, telegram_user_id, telegram_chat_id, display_name,
             role, settings, created_at, updated_at, deleted_at
         ) VALUES ($1, $2, $3, $3, 'Deleted', 'member', '{}'::jsonb, now(), now(), now())",
    )
    .bind(deleted_member_id)
    .bind(household.household_id)
    .bind(deleted_tg)
    .execute(&db.pool)
    .await
    .expect("deleted member");

    // GET: 404 на чужого, удалённого и несуществующего участника.
    for missing_id in [foreign.owner_id, deleted_member_id, Uuid::now_v7()] {
        let (status, body) = support::request(
            &app,
            Method::GET,
            &format!("/api/v1/members/{missing_id}/notifications"),
            Some(&read_token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"]["code"], "not_found");
    }

    // GET: 200 с нормализованным NotificationSettings.
    let (status, body) = support::request(
        &app,
        Method::GET,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&read_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["lead_minutes"], 15);
    assert_eq!(body["task_reminder_offsets"], json!([15]));
    assert_eq!(body["event_reminder_offsets"], json!([]));
    assert_eq!(body["digest_scope"], "all");
    assert_eq!(body["reminder_min_priority"], "all");
    assert_eq!(body["overdue_min_priority"], "all");
    assert_eq!(body["urgent_bypass_quiet_hours"], false);

    // Сохраняем посторонний ключ в users.settings ("shopping"), чтобы проверить сохранность.
    sqlx::query(
        "UPDATE users
         SET settings = jsonb_set(settings, '{shopping}', '{\"modes\":{}}'::jsonb, true)
         WHERE id = $1",
    )
    .bind(household.owner_id)
    .execute(&db.pool)
    .await
    .expect("seed shopping settings");

    // PATCH: 403 при отсутствии ha:write до 422.
    let (status, body) = support::request(
        &app,
        Method::PATCH,
        "/api/v1/members/not-a-uuid/notifications",
        Some(&read_token),
        Some(json!({"unknown_field": true})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // PATCH: 422 на не-UUID.
    let (status, body) = support::request(
        &app,
        Method::PATCH,
        "/api/v1/members/not-a-uuid/notifications",
        Some(&write_token),
        Some(json!({"reminders_enabled": false})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // PATCH: 422 на неизвестное поле, опечатки enum и явный null в non-nullable полях.
    for invalid_payload in [
        json!({"unknown_field": 1}),
        json!({"reminder_min_priority": "critical"}),
        json!({"overdue_min_priority": "critical"}),
        json!({"digest_scope": "family"}),
        json!({"reminders_enabled": null}),
        json!({"lead_minutes": null}),
        json!({"task_reminder_offsets": []}),
        json!({"task_reminder_offsets": null}),
        json!({"lead_minutes": 30, "task_reminder_offsets": [60]}),
    ] {
        let (status, body) = support::request(
            &app,
            Method::PATCH,
            &format!("/api/v1/members/{}/notifications", household.owner_id),
            Some(&write_token),
            Some(invalid_payload.clone()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "expected 422 for {invalid_payload}: {body}"
        );
        assert_eq!(body["error"]["code"], "validation_error");
    }

    // PATCH: 404 на чужого/удалённого участника ДО 422 по полям тела.
    for missing_id in [foreign.owner_id, deleted_member_id] {
        for bad_business_body in [
            json!({"digest_view_id": Uuid::now_v7()}),
            json!({"task_reminder_offsets": []}),
            json!({"task_reminder_offsets": null}),
            json!({"lead_minutes": 30, "task_reminder_offsets": [60]}),
        ] {
            let (status, body) = support::request(
                &app,
                Method::PATCH,
                &format!("/api/v1/members/{missing_id}/notifications"),
                Some(&write_token),
                Some(bad_business_body.clone()),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "expected 404 before 422 for {missing_id} with {bad_business_body}: {body}"
            );
            assert_eq!(body["error"]["code"], "not_found");
        }
    }

    // PATCH: lead_minutes обновляет task_reminder_offsets; task_reminder_offsets [10080] синхронизирует lead_minutes = 1440.
    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&rw_token),
        Some(json!({"lead_minutes": 30})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["lead_minutes"], 30);
    assert_eq!(body["task_reminder_offsets"], json!([30]));

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&rw_token),
        Some(json!({"task_reminder_offsets": [10080]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["lead_minutes"], 1440);
    assert_eq!(body["task_reminder_offsets"], json!([10080]));

    // PATCH: event_reminder_offsets задаётся и сбрасывается через [] и null.
    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&rw_token),
        Some(json!({"event_reminder_offsets": [60, 1440]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["event_reminder_offsets"], json!([1440, 60]));

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&rw_token),
        Some(json!({"event_reminder_offsets": []})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["event_reminder_offsets"], json!([]));

    let (status, _) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&rw_token),
        Some(json!({"event_reminder_offsets": [30]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&rw_token),
        Some(json!({"event_reminder_offsets": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["event_reminder_offsets"], json!([]));

    // Создаём сохранённые виды для проверки digest_view_id.
    let create_view = |payload: Value| {
        let app = app.clone();
        let rw_token = rw_token.clone();
        async move {
            let (status, body) = support::request(
                &app,
                Method::POST,
                "/api/v1/views",
                Some(&rw_token),
                Some(payload),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            Uuid::parse_str(body["id"].as_str().expect("view id")).expect("uuid")
        }
    };

    let hh_view_id = create_view(json!({
        "name": "Срочные",
        "scope": "household",
        "filter": {"priority": "high"}
    }))
    .await;
    let owner_personal_view_id = create_view(json!({
        "name": "Мои",
        "scope": "personal",
        "owner_user_id": household.owner_id,
        "filter": {"status": "open"}
    }))
    .await;
    let member_personal_view_id = create_view(json!({
        "name": "Чужие личные",
        "scope": "personal",
        "owner_user_id": household.member_id,
        "filter": {"status": "open"}
    }))
    .await;
    let shopping_kind_view_id = create_view(json!({
        "name": "Покупки",
        "scope": "household",
        "filter": {"list_kind": "shopping"}
    }))
    .await;
    let checklist_kind_view_id = create_view(json!({
        "name": "Чеклисты",
        "scope": "household",
        "filter": {"list_kind": "checklist"}
    }))
    .await;
    let done_view_id = create_view(json!({
        "name": "Готовые",
        "scope": "household",
        "filter": {"status": "done"}
    }))
    .await;

    // Создаём список покупок, привязываем вид по list_id и мягко удаляем список.
    let (status, temp_shop) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists",
        Some(&rw_token),
        Some(json!({"kind": "shopping", "name": "Временные покупки"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{temp_shop}");
    let temp_shop_id = Uuid::parse_str(temp_shop["id"].as_str().expect("id")).expect("uuid");
    let deleted_shop_view_id = create_view(json!({
        "name": "Удалённый список покупок",
        "scope": "household",
        "filter": {"list_id": temp_shop_id}
    }))
    .await;
    let (status, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/lists/{temp_shop_id}"),
        Some(&rw_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Невидимые и несовместимые digest_view_id -> 422.
    for bad_view in [
        Uuid::now_v7(),
        member_personal_view_id,
        shopping_kind_view_id,
        checklist_kind_view_id,
        done_view_id,
        deleted_shop_view_id,
    ] {
        let (status, body) = support::request(
            &app,
            Method::PATCH,
            &format!("/api/v1/members/{}/notifications", household.owner_id),
            Some(&rw_token),
            Some(json!({"digest_view_id": bad_view})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "expected 422 for view {bad_view}: {body}"
        );
        assert_eq!(body["error"]["code"], "validation_error");
    }

    // Совместимые household и personal виды -> 200, затем null -> очистка.
    for good_view in [hh_view_id, owner_personal_view_id] {
        let (status, body) = support::request(
            &app,
            Method::PATCH,
            &format!("/api/v1/members/{}/notifications", household.owner_id),
            Some(&rw_token),
            Some(json!({"digest_view_id": good_view})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["digest_view_id"], good_view.to_string());
    }
    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&rw_token),
        Some(json!({"digest_view_id": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["digest_view_id"].is_null());

    // Прочие ключи users.settings ("shopping") сохранены.
    let saved_settings: Value = sqlx::query_scalar("SELECT settings FROM users WHERE id = $1")
        .bind(household.owner_id)
        .fetch_one(&db.pool)
        .await
        .expect("settings");
    assert_eq!(saved_settings["shopping"], json!({"modes": {}}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn member_notifications_patch_reconciles_deferred_deliveries() {
    use std::sync::Arc;
    use tasklerq::http::router::{AppState, build_router};
    use tasklerq::security_audit::Audit;

    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;

    let msk = chrono_tz::Europe::Moscow;
    let day = chrono::NaiveDate::from_ymd_opt(2026, 5, 10).expect("date");
    let night_23 = support::notifications::local_utc(msk, day, 23, 0);
    let morning_08 = support::notifications::local_utc(msk, day + Duration::days(1), 8, 0);
    let morning_09 = support::notifications::local_utc(msk, day + Duration::days(1), 9, 0);

    support::notifications::quiet_settings(&db.pool, household.owner_id, true).await;

    // Создаём 2 задачи: срочную и обычную, плюс ещё одну срочную для сценария мультипольного PATCH.
    let create_task = |title: &str, priority: &str, due_at: chrono::DateTime<Utc>| {
        let pool = db.pool.clone();
        let token = token.clone();
        let title = title.to_owned();
        let priority = priority.to_owned();
        async move {
            let app = support::app(&pool);
            let (status, body) = support::request(
                &app,
                Method::POST,
                &format!("/api/v1/lists/{}/items", household.tasks_list_id),
                Some(&token),
                Some(json!({
                    "title": title,
                    "priority": priority,
                    "due_at": due_at,
                    "assignee_user_id": household.owner_id,
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            Uuid::parse_str(body["id"].as_str().expect("id")).expect("uuid")
        }
    };

    let urgent_due = night_23 + Duration::minutes(10);
    let normal_due = night_23 + Duration::minutes(12);
    let urgent_id = create_task("Срочно ночью", "urgent", urgent_due).await;
    let normal_id = create_task("Обычно ночью", "normal", normal_due).await;

    // Вставляем отложенные (deferred) доставки: срочное напоминание, обычное и утреннюю сводку.
    let insert_deferred = |kind: &'static str, item_id: Option<Uuid>, key: String| {
        let pool = db.pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO notification_deliveries (
                     id, household_id, user_id, item_id, kind, occurrence_key,
                     scheduled_at, status, deferred, created_at, updated_at
                 ) VALUES ($1, $2, $3, $4, $5::notification_kind, $6, $7, 'pending', true, $8, $8)",
            )
            .bind(Uuid::now_v7())
            .bind(household.household_id)
            .bind(household.owner_id)
            .bind(item_id)
            .bind(kind)
            .bind(key)
            .bind(morning_08)
            .bind(night_23)
            .execute(&pool)
            .await
            .expect("insert deferred");
        }
    };

    insert_deferred(
        "reminder",
        Some(urgent_id),
        format!("{}#m15", urgent_due.to_rfc3339()),
    )
    .await;
    insert_deferred(
        "reminder",
        Some(normal_id),
        format!("{}#m15", normal_due.to_rfc3339()),
    )
    .await;
    insert_deferred("digest", None, format!("digest:{}", day.format("%Y-%m-%d"))).await;

    let fixed_app = build_router(
        AppState::new(db.pool.clone(), Audit::new(db.pool.clone()))
            .with_clock(Arc::new(move || night_23)),
    );

    // 1. Включение urgent_bypass_quiet_hours в тихие часы выпускает ТОЛЬКО срочное (без сводки и обычного).
    let (status, body) = support::request(
        &fixed_app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&token),
        Some(json!({"urgent_bypass_quiet_hours": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["urgent_bypass_quiet_hours"], true);

    let urgent_status: String = sqlx::query_scalar(
        "SELECT status::text FROM notification_deliveries WHERE user_id = $1 AND item_id = $2 AND kind = 'reminder'",
    )
    .bind(household.owner_id)
    .bind(urgent_id)
    .fetch_one(&db.pool)
    .await
    .expect("urgent status");
    let normal_row: (String, bool, chrono::DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at FROM notification_deliveries WHERE user_id = $1 AND item_id = $2 AND kind = 'reminder'",
    )
    .bind(household.owner_id)
    .bind(normal_id)
    .fetch_one(&db.pool)
    .await
    .expect("normal row");
    let digest_status: String = sqlx::query_scalar(
        "SELECT status::text FROM notification_deliveries WHERE user_id = $1 AND kind = 'digest'",
    )
    .bind(household.owner_id)
    .fetch_one(&db.pool)
    .await
    .expect("digest status");

    assert_eq!(urgent_status, "sent");
    assert_eq!(normal_row.0, "pending");
    assert!(normal_row.1);
    assert_eq!(digest_status, "pending");

    // 2. Мультипольный PATCH (urgent_bypass_quiet_hours: false -> true + сдвиг quiet_end на 09:00):
    // сначала выключим bypass, добавим второе срочное, затем одним PATCH включим bypass и сдвинем quiet_end.
    let (status, _) = support::request(
        &fixed_app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&token),
        Some(json!({"urgent_bypass_quiet_hours": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let urgent2_due = night_23 + Duration::minutes(14);
    let urgent2_id = create_task("Второе срочное", "urgent", urgent2_due).await;
    insert_deferred(
        "reminder",
        Some(urgent2_id),
        format!("{}#m15", urgent2_due.to_rfc3339()),
    )
    .await;

    let (status, body) = support::request(
        &fixed_app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&token),
        Some(json!({"urgent_bypass_quiet_hours": true, "quiet_end": "09:00"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let urgent2_status: String = sqlx::query_scalar(
        "SELECT status::text FROM notification_deliveries WHERE user_id = $1 AND item_id = $2 AND kind = 'reminder'",
    )
    .bind(household.owner_id)
    .bind(urgent2_id)
    .fetch_one(&db.pool)
    .await
    .expect("urgent2 status");
    let normal_after_shift: (String, chrono::DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, scheduled_at FROM notification_deliveries WHERE user_id = $1 AND item_id = $2 AND kind = 'reminder'",
    )
    .bind(household.owner_id)
    .bind(normal_id)
    .fetch_one(&db.pool)
    .await
    .expect("normal shifted");

    assert_eq!(urgent2_status, "sent");
    assert_eq!(normal_after_shift.0, "pending");
    assert_eq!(normal_after_shift.1, morning_09);

    let digest_after_shift: (String, bool, chrono::DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at FROM notification_deliveries WHERE user_id = $1 AND kind = 'digest'",
    )
    .bind(household.owner_id)
    .fetch_one(&db.pool)
    .await
    .expect("digest shifted");
    assert_eq!(digest_after_shift, ("pending".to_owned(), true, morning_09));

    // 3. Выключение тихих часов выпускает оставшиеся обычное напоминание и сводку.
    let (status, body) = support::request(
        &fixed_app,
        Method::PATCH,
        &format!("/api/v1/members/{}/notifications", household.owner_id),
        Some(&token),
        Some(json!({"quiet_hours_enabled": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let normal_final: String = sqlx::query_scalar(
        "SELECT status::text FROM notification_deliveries WHERE user_id = $1 AND item_id = $2 AND kind = 'reminder'",
    )
    .bind(household.owner_id)
    .bind(normal_id)
    .fetch_one(&db.pool)
    .await
    .expect("normal final");
    let digest_final: String = sqlx::query_scalar(
        "SELECT status::text FROM notification_deliveries WHERE user_id = $1 AND kind = 'digest'",
    )
    .bind(household.owner_id)
    .fetch_one(&db.pool)
    .await
    .expect("digest final");

    assert_eq!(normal_final, "sent");
    assert_eq!(digest_final, "sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item_reminder_fields_api_contract() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = support::app(&db.pool);

    let remind_at = Utc.with_ymd_and_hms(2026, 12, 26, 15, 0, 0).unwrap();
    let due_at = Utc.with_ymd_and_hms(2026, 12, 27, 10, 0, 0).unwrap();

    // 1. Создание задачи без срока с remind_at.
    let (status, task_no_due) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Позвонить врачу",
            "remind_at": remind_at,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{task_no_due}");
    assert_eq!(task_no_due["reminder_mode"], "default");
    assert!(task_no_due["reminder_offsets"].is_null());
    assert_eq!(task_no_due["remind_at"], json!(remind_at));

    // 2. Создание задачи со сроком, reminder_mode = custom и reminder_offsets = [60, 1440] -> нормализуется в [1440, 60].
    let (status, custom_task) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Оплатить налоги",
            "due_at": due_at,
            "reminder_mode": "custom",
            "reminder_offsets": [60, 1440],
            "remind_at": remind_at,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{custom_task}");
    assert_eq!(custom_task["reminder_mode"], "custom");
    assert_eq!(custom_task["reminder_offsets"], json!([1440, 60]));
    assert_eq!(custom_task["remind_at"], json!(remind_at));
    let custom_task_id = custom_task["id"].as_str().expect("id").to_owned();

    // 3. Создание события с custom и remind_at.
    let (status, custom_event) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.events_list_id),
        Some(&token),
        Some(json!({
            "title": "Приём у врача",
            "due_at": due_at,
            "reminder_mode": "custom",
            "reminder_offsets": [30, 1440],
            "remind_at": remind_at,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{custom_event}");
    assert_eq!(custom_event["reminder_mode"], "custom");
    assert_eq!(custom_event["reminder_offsets"], json!([1440, 30]));
    assert_eq!(custom_event["remind_at"], json!(remind_at));

    // 4. Отображение в GET /api/v1/snapshot.
    let (status, snapshot) =
        support::request(&app, Method::GET, "/api/v1/snapshot", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{snapshot}");
    let snap_item = snapshot["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["id"] == custom_task_id)
        .expect("custom task in snapshot");
    assert_eq!(snap_item["reminder_mode"], "custom");
    assert_eq!(snap_item["reminder_offsets"], json!([1440, 60]));
    assert_eq!(snap_item["remind_at"], json!(remind_at));

    // 5. PATCH: reminder_mode = mute автоочищает reminder_offsets и remind_at.
    let (status, muted) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{custom_task_id}"),
        Some(&token),
        Some(json!({
            "version": 1,
            "reminder_mode": "mute",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{muted}");
    assert_eq!(muted["reminder_mode"], "mute");
    assert!(muted["reminder_offsets"].is_null());
    assert!(muted["remind_at"].is_null());

    // 6. PATCH: reminder_mode = null сбрасывает в default.
    let (status, reset) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{custom_task_id}"),
        Some(&token),
        Some(json!({
            "version": 2,
            "reminder_mode": null,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reset}");
    assert_eq!(reset["reminder_mode"], "default");

    // 7. 422 на опечатку "reminder_mode": "muted" в POST и PATCH (не сбрасывается молча в default).
    let (status, body) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Опечатка",
            "reminder_mode": "muted",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{custom_task_id}"),
        Some(&token),
        Some(json!({
            "version": 3,
            "reminder_mode": "muted",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    // 8. 422 на mute + remind_at в POST и PATCH.
    let (status, body) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.tasks_list_id),
        Some(&token),
        Some(json!({
            "title": "Конфликт",
            "reminder_mode": "mute",
            "remind_at": remind_at,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, body) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{custom_task_id}"),
        Some(&token),
        Some(json!({
            "version": 3,
            "reminder_mode": "mute",
            "remind_at": remind_at,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // 9. 422 на Shopping и Checklist.
    let (status, checklist) = support::request(
        &app,
        Method::POST,
        "/api/v1/lists",
        Some(&token),
        Some(json!({"kind": "checklist", "name": "Чеклист"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{checklist}");
    let checklist_id = checklist["id"].as_str().expect("id").to_owned();

    for list_id in [household.shopping_list_id.to_string(), checklist_id] {
        let (status, body) = support::request(
            &app,
            Method::POST,
            &format!("/api/v1/lists/{list_id}/items"),
            Some(&token),
            Some(json!({
                "title": "Нельзя напоминать",
                "remind_at": remind_at,
            })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "expected 422 for list {list_id}: {body}"
        );
    }
}
