//! Интеграционные тесты категорий покупок, магазинов, автокатегоризации,
//! REST API `/api/v1/shopping/*` и экспорта `admin::export`.

use crate::support;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{DateTime, Duration, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tasklerq::admin;
use tasklerq::config::TenancyMode;
use tasklerq::domain::error::DomainError;
use tasklerq::domain::models::{Field, ItemPatch, ListKind};
use tasklerq::domain::shopping::{
    DEFAULT_SHOPPING_CATEGORIES, MAX_CATEGORY_MEMORY, MAX_SHOPPING_CATEGORIES, MAX_SHOPPING_STORES,
    ShoppingSortMode,
};
use tasklerq::domain::validation::validate_new_item;
use tasklerq::http::router::{AppState, build_router};
use tasklerq::security_audit::Audit;
use tasklerq::storage::repositories::shopping::MoveDirection;
use tasklerq::storage::repositories::{items, lists, shopping};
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

fn assert_error_envelope(body: &Value, expected_code: &str) {
    let error = body
        .get("error")
        .and_then(Value::as_object)
        .unwrap_or_else(|| {
            panic!("expected JSON error envelope `{{\"error\":{{...}}}}`, got: {body}")
        });
    assert_eq!(
        error.get("code").and_then(Value::as_str),
        Some(expected_code),
        "unexpected error.code: {body}"
    );
    assert!(
        error.get("message").and_then(Value::as_str).is_some(),
        "error.message should be present: {body}"
    );
}

fn item_titles(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|entry| entry["title"].as_str().expect("title").to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_creation_seeds_default_categories_and_enforces_isolation_and_boundaries() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let now = support::utc(2026, 12, 10, 10, 0);

    let mut conn = db.pool.acquire().await.expect("conn");

    // 1. Предзаполнение 11 стартовых редактируемых отделов при создании household.
    let categories = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("list categories");
    assert_eq!(categories.len(), DEFAULT_SHOPPING_CATEGORIES.len());
    let names: Vec<&str> = categories.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, DEFAULT_SHOPPING_CATEGORIES);
    let positions: Vec<i32> = categories.iter().map(|c| c.position).collect();
    assert_eq!(positions, (0..11).collect::<Vec<i32>>());

    // Стартовый отдел можно переименовать и удалить.
    let renamed = shopping::rename_category(
        &mut conn,
        household.household_id,
        categories[10].id,
        "Разное",
        now,
    )
    .await
    .expect("rename default category");
    assert_eq!(renamed.name, "Разное");
    shopping::delete_category(&mut conn, household.household_id, categories[10].id, now)
        .await
        .expect("delete default category");
    let remaining = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("list remaining");
    assert_eq!(remaining.len(), 10);

    // 2. list_stores с двумя магазинами (один с настроенным порядком, второй с пустым)
    // и изоляция от чужого household.
    let store_configured = shopping::create_store(&mut conn, household.household_id, "Лента", now)
        .await
        .expect("configured store");
    let store_empty = shopping::create_store(
        &mut conn,
        household.household_id,
        "Пятёрочка",
        now + Duration::seconds(1),
    )
    .await
    .expect("empty store");
    let configured_order = vec![remaining[2].id, remaining[0].id];
    shopping::set_store_order(
        &mut conn,
        household.household_id,
        store_configured.id,
        &configured_order,
        now + Duration::seconds(2),
    )
    .await
    .expect("set store order");

    let foreign_cats = shopping::list_categories(&mut conn, foreign.household_id)
        .await
        .expect("foreign categories");
    let foreign_store = shopping::create_store(&mut conn, foreign.household_id, "Чужой", now)
        .await
        .expect("foreign store");
    shopping::set_store_order(
        &mut conn,
        foreign.household_id,
        foreign_store.id,
        &[foreign_cats[0].id],
        now,
    )
    .await
    .expect("foreign store order");

    let listed = shopping::list_stores(&mut conn, household.household_id)
        .await
        .expect("list stores");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, store_configured.id);
    assert_eq!(listed[0].category_ids, configured_order);
    assert_eq!(listed[1].id, store_empty.id);
    assert!(listed[1].category_ids.is_empty());

    // 3. Негативные проверки изоляции по household_id -> NotFound.
    let missing_id = Uuid::now_v7();
    for bad_cat in [foreign_cats[0].id, missing_id] {
        assert!(matches!(
            shopping::delete_category(&mut conn, household.household_id, bad_cat, now).await,
            Err(DomainError::NotFound)
        ));
        assert!(matches!(
            shopping::rename_category(&mut conn, household.household_id, bad_cat, "X", now).await,
            Err(DomainError::NotFound)
        ));
        assert!(matches!(
            shopping::move_category_in_store(
                &mut conn,
                household.household_id,
                store_configured.id,
                bad_cat,
                MoveDirection::Up,
                now,
            )
            .await,
            Err(DomainError::NotFound)
        ));
    }
    for bad_store in [foreign_store.id, missing_id] {
        assert!(matches!(
            shopping::delete_store(&mut conn, household.household_id, bad_store).await,
            Err(DomainError::NotFound)
        ));
        assert!(matches!(
            shopping::rename_store(&mut conn, household.household_id, bad_store, "Y", now).await,
            Err(DomainError::NotFound)
        ));
        assert!(matches!(
            shopping::move_category_in_store(
                &mut conn,
                household.household_id,
                bad_store,
                remaining[0].id,
                MoveDirection::Down,
                now,
            )
            .await,
            Err(DomainError::NotFound)
        ));
    }

    // 4. Граничный MoveDirection::Down на последнем элементе (len - 1) и Up на первом (0).
    let moved_up_edge = shopping::move_category_in_store(
        &mut conn,
        household.household_id,
        store_configured.id,
        configured_order[0],
        MoveDirection::Up,
        now + Duration::seconds(3),
    )
    .await
    .expect("move up on first");
    assert_eq!(moved_up_edge.category_ids.len(), remaining.len());
    assert_eq!(moved_up_edge.category_ids[0], configured_order[0]);
    assert_eq!(moved_up_edge.category_ids[1], configured_order[1]);

    let last_id = *moved_up_edge.category_ids.last().expect("last category");
    let moved_down_edge = shopping::move_category_in_store(
        &mut conn,
        household.household_id,
        store_configured.id,
        last_id,
        MoveDirection::Down,
        now + Duration::seconds(4),
    )
    .await
    .expect("move down on last");
    assert_eq!(moved_down_edge.category_ids, moved_up_edge.category_ids);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_categorization_memory_lifecycle_and_punctuation_titles() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = support::utc(2026, 12, 10, 12, 0);
    let actor = household.owner();

    let mut conn = db.pool.acquire().await.expect("conn");
    let categories = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("categories");
    let cat_frozen = categories
        .iter()
        .find(|c| c.name == "Заморозка")
        .expect("frozen")
        .id;
    let cat_dairy = categories
        .iter()
        .find(|c| c.name == "Молочное и яйца")
        .expect("dairy")
        .id;
    drop(conn);

    // 1. Field::Value обучает память household.
    let mut syrniki_new = support::new_item(household.shopping_list_id, "Сырники");
    syrniki_new.category_id = Field::Value(cat_frozen);
    let syrniki = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        syrniki_new,
    )
    .await;
    assert_eq!(syrniki.category_id, Some(cat_frozen));

    // 2. Field::Missing -> память (с нормализацией регистра/ё) -> NULL для незнакомых.
    let syrniki_auto = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        support::new_item(household.shopping_list_id, "  сырники! "),
    )
    .await;
    assert_eq!(syrniki_auto.category_id, Some(cat_frozen));

    let unknown = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        support::new_item(household.shopping_list_id, "Незнакомая позиция"),
    )
    .await;
    assert_eq!(unknown.category_id, None);

    // 3. Field::Null при создании отключает автокатегоризацию, не удаляя память.
    let mut syrniki_null_new = support::new_item(household.shopping_list_id, "сырники");
    syrniki_null_new.category_id = Field::Null;
    let syrniki_null = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        syrniki_null_new,
    )
    .await;
    assert_eq!(syrniki_null.category_id, None);

    let mut conn = db.pool.acquire().await.expect("conn");
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "сырники")
            .await
            .expect("lookup"),
        Some(cat_frozen)
    );

    // 4. Снятие категории в PATCH (Field::Null) удаляет правило даже при уже None
    // и не подставляет отдел повторно.
    let cleared_noop = items::update(
        &mut conn,
        household.household_id,
        &actor,
        syrniki_null.id,
        syrniki_null.version,
        ItemPatch {
            category_id: Field::Null,
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(10),
    )
    .await
    .expect("patch null when already none");
    assert_eq!(cleared_noop.category_id, None);
    assert_eq!(cleared_noop.version, syrniki_null.version);
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "сырники")
            .await
            .expect("lookup after clear"),
        None
    );
    drop(conn);

    // Повторное создание «сырники» с Field::Missing теперь остаётся без категории.
    let syrniki_after_forget = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        support::new_item(household.shopping_list_id, "сырники"),
    )
    .await;
    assert_eq!(syrniki_after_forget.category_id, None);

    // 5. Сброс непустой категории Some(cat_dairy) -> Field::Null (в т.ч. при одновременной смене title):
    // category_id == None, инкремент version и lookup_memory == None по итоговому title.
    let mut kefir_new = support::new_item(household.shopping_list_id, "Кефир");
    kefir_new.category_id = Field::Value(cat_dairy);
    let kefir = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        kefir_new,
    )
    .await;
    let mut ryazhenka_new = support::new_item(household.shopping_list_id, "Ряженка");
    ryazhenka_new.category_id = Field::Value(cat_dairy);
    let _ryazhenka = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &actor,
        ryazhenka_new,
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("conn");
    let renamed_and_cleared = items::update(
        &mut conn,
        household.household_id,
        &actor,
        kefir.id,
        kefir.version,
        ItemPatch {
            title: Some("Ряженка".into()),
            category_id: Field::Null,
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(20),
    )
    .await
    .expect("patch rename + null category");
    assert_eq!(renamed_and_cleared.title, "Ряженка");
    assert_eq!(renamed_and_cleared.category_id, None);
    assert_eq!(renamed_and_cleared.version, kefir.version + 1);
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "Ряженка")
            .await
            .expect("lookup final title"),
        None
    );

    // 6. Правка опечатки в title (Field::Missing) сохраняет отдел.
    let typo_fixed = items::update(
        &mut conn,
        household.household_id,
        &actor,
        syrniki.id,
        syrniki.version,
        ItemPatch {
            title: Some("Сырники творожные".into()),
            category_id: Field::Missing,
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now + Duration::seconds(30),
    )
    .await
    .expect("patch typo");
    assert_eq!(typo_fixed.title, "Сырники творожные");
    assert_eq!(typo_fixed.category_id, Some(cat_frozen));

    // 7. Пунктуационное название "..." с явным category_id сохраняет отдел без 500 и не пишет в память.
    let mem_before = shopping::list_memory(&mut conn, household.household_id)
        .await
        .expect("memory before")
        .len();
    drop(conn);

    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = app_at(&db.pool, now + Duration::seconds(40));
    let (status, dots) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.shopping_list_id),
        Some(&token),
        Some(json!({
            "title": "...",
            "category_id": cat_frozen
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dots}");
    assert_eq!(dots["category_id"], cat_frozen.to_string());

    let mut conn = db.pool.acquire().await.expect("conn");
    let mem_after = shopping::list_memory(&mut conn, household.household_id)
        .await
        .expect("memory after")
        .len();
    assert_eq!(
        mem_before, mem_after,
        "punctuation-only title must not be written to category memory"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn category_memory_evicts_oldest_over_limit_by_updated_at_and_title() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let base = support::utc(2026, 1, 1, 0, 0);

    let mut conn = db.pool.acquire().await.expect("conn");
    let cat_id = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("categories")[0]
        .id;
    let foreign_cat_id = shopping::list_categories(&mut conn, foreign.household_id)
        .await
        .expect("foreign categories")[0]
        .id;

    // Запись в чужом household старше всех — вытеснение не должно её затронуть.
    shopping::remember_category(
        &mut conn,
        foreign.household_id,
        "чужая старая запись",
        foreign_cat_id,
        base - Duration::days(10),
    )
    .await
    .expect("foreign memory");

    // Заполняем ровно MAX_CATEGORY_MEMORY (2000) записей:
    // две самые старые имеют одинаковый updated_at = base, чтобы проверить tie-breaker normalized_title ASC.
    let mut titles = Vec::with_capacity(MAX_CATEGORY_MEMORY);
    let mut timestamps = Vec::with_capacity(MAX_CATEGORY_MEMORY);
    titles.push("aaaa_oldest_evicted".to_owned());
    timestamps.push(base);
    titles.push("bbbb_oldest_tie_kept".to_owned());
    timestamps.push(base);
    for idx in 2..MAX_CATEGORY_MEMORY {
        titles.push(format!("item_{idx:04}"));
        timestamps.push(base + Duration::seconds(i64::try_from(idx).expect("idx")));
    }

    sqlx::query(
        "INSERT INTO shopping_category_memory (household_id, normalized_title, category_id, updated_at)
         SELECT $1, title, $2, ts
         FROM UNNEST($3::text[], $4::timestamptz[]) AS t(title, ts)",
    )
    .bind(household.household_id)
    .bind(cat_id)
    .bind(&titles)
    .bind(&timestamps)
    .execute(&mut *conn)
    .await
    .expect("seed 2000 memory rows");

    // 2001-я запись вытесняет самую старую по (updated_at ASC, normalized_title ASC).
    shopping::remember_category(
        &mut conn,
        household.household_id,
        "новая 2001 запись",
        cat_id,
        base + Duration::hours(10),
    )
    .await
    .expect("remember 2001st");

    let all = shopping::list_memory(&mut conn, household.household_id)
        .await
        .expect("list memory");
    assert_eq!(all.len(), MAX_CATEGORY_MEMORY);
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "aaaa_oldest_evicted")
            .await
            .expect("lookup evicted"),
        None,
        "oldest by (updated_at ASC, normalized_title ASC) must be evicted"
    );
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "bbbb_oldest_tie_kept")
            .await
            .expect("lookup tie sibling"),
        Some(cat_id),
        "second oldest tie sibling must remain"
    );
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "новая 2001 запись")
            .await
            .expect("lookup newest"),
        Some(cat_id)
    );
    assert_eq!(
        shopping::lookup_memory(&mut conn, foreign.household_id, "чужая старая запись")
            .await
            .expect("lookup foreign"),
        Some(foreign_cat_id),
        "eviction must be isolated per household"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_shopping_lists_reject_category_id_in_domain_and_rest_api() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let now = support::utc(2026, 12, 10, 14, 0);
    let today = support::date(2026, 12, 10);
    let actor = household.owner();

    let mut conn = db.pool.acquire().await.expect("conn");
    let checklist = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Checklist,
        "Сборы",
        now,
    )
    .await
    .expect("checklist");
    let cat_id = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("categories")[0]
        .id;
    drop(conn);

    let targets = [
        (ListKind::Checklist, checklist.id),
        (ListKind::Tasks, household.tasks_list_id),
        (ListKind::Events, household.events_list_id),
    ];

    // 1. Доменная валидация validate_new_item отклоняет Field::Value для не-Shopping.
    for (kind, list_id) in targets {
        let mut new_item = support::new_item(list_id, "Тест");
        if kind == ListKind::Events {
            new_item.due_date = Some(today);
        }
        new_item.category_id = Field::Value(cat_id);
        let err = validate_new_item(kind, "Europe/Moscow", new_item, today)
            .expect_err("non-shopping must reject category_id");
        assert!(
            matches!(err, DomainError::Validation(_)),
            "expected Validation for {kind:?}, got {err:?}"
        );
    }

    // 2. Доменный items::update отклоняет Field::Value для не-Shopping.
    let mut existing_ids = Vec::new();
    for (kind, list_id) in targets {
        let mut base = support::new_item(list_id, "Базовый");
        if kind == ListKind::Events {
            base.due_date = Some(today);
        }
        let item = support::create_item(&db.pool, &household, list_id, &actor, base).await;
        existing_ids.push((kind, item.id, item.version));

        let mut conn = db.pool.acquire().await.expect("conn");
        let err = items::update(
            &mut conn,
            household.household_id,
            &actor,
            item.id,
            item.version,
            ItemPatch {
                category_id: Field::Value(cat_id),
                ..ItemPatch::default()
            },
            "Europe/Moscow",
            now,
        )
        .await
        .expect_err("update non-shopping must reject category_id");
        assert!(
            matches!(err, DomainError::Validation(_)),
            "expected Validation on update for {kind:?}, got {err:?}"
        );
    }

    // 3. REST API возвращает 422 на POST и PATCH для Checklist, Tasks, Events.
    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let app = app_at(&db.pool, now);

    for (kind, list_id) in targets {
        let payload = if kind == ListKind::Events {
            json!({
                "title": "Событие",
                "due_date": "2026-12-10",
                "category_id": cat_id
            })
        } else {
            json!({
                "title": "Элемент",
                "category_id": cat_id
            })
        };
        let (status, body) = support::request(
            &app,
            Method::POST,
            &format!("/api/v1/lists/{list_id}/items"),
            Some(&token),
            Some(payload),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "POST {kind:?}: {body}"
        );
        assert_error_envelope(&body, "validation_error");
    }

    for (kind, item_id, version) in existing_ids {
        let (status, body) = support::request(
            &app,
            Method::PATCH,
            &format!("/api/v1/items/{item_id}"),
            Some(&token),
            Some(json!({
                "version": version,
                "category_id": cat_id
            })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "PATCH {kind:?}: {body}"
        );
        assert_error_envelope(&body, "validation_error");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_category_updates_items_for_snapshot_without_version_bump_and_undo_degrades() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let t1 = support::utc(2026, 12, 10, 10, 0);
    let t2 = support::utc(2026, 12, 10, 10, 1);
    let t3 = support::utc(2026, 12, 10, 10, 2);
    let t4 = support::utc(2026, 12, 10, 10, 3);

    let mut conn = db.pool.acquire().await.expect("conn");
    let cat_pets = shopping::create_category(&mut conn, household.household_id, "Зоотовары", t1)
        .await
        .expect("pets category");
    let cat_other = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("categories")[0]
        .id;
    let store = shopping::create_store(&mut conn, household.household_id, "Ашан", t1)
        .await
        .expect("store");
    shopping::set_store_order(
        &mut conn,
        household.household_id,
        store.id,
        &[cat_pets.id, cat_other],
        t1,
    )
    .await
    .expect("store order");

    let mut new_food = support::new_item(household.shopping_list_id, "Корм");
    new_food.category_id = Field::Value(cat_pets.id);
    let validated = validate_new_item(
        ListKind::Shopping,
        "Europe/Moscow",
        new_food,
        support::date(2026, 12, 10),
    )
    .expect("validate");
    let food = items::create(
        &mut conn,
        household.household_id,
        &actor,
        household.shopping_list_id,
        validated,
        None,
        t1,
    )
    .await
    .expect("create food");
    assert_eq!(food.category_id, Some(cat_pets.id));
    assert_eq!(food.version, 1);

    // Обновляем заметку в t2, чтобы у undo_last был снимок before с category_id = Some(cat_pets.id).
    let updated = items::update(
        &mut conn,
        household.household_id,
        &actor,
        food.id,
        food.version,
        ItemPatch {
            notes: Field::Value("сухой".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        t2,
    )
    .await
    .expect("update notes");
    assert_eq!(updated.version, 2);
    assert_eq!(updated.category_id, Some(cat_pets.id));

    // Удаляем категорию в t3: items.category_id -> NULL, items.updated_at -> t3, version прежний (2).
    shopping::delete_category(&mut conn, household.household_id, cat_pets.id, t3)
        .await
        .expect("delete category");

    let (snap_items, deleted_ids) = items::snapshot(&mut conn, household.household_id, Some(t2))
        .await
        .expect("incremental snapshot");
    assert!(deleted_ids.is_empty());
    let snap_food = snap_items
        .iter()
        .find(|i| i.id == food.id)
        .expect("deleted category item must appear in incremental HA snapshot");
    assert_eq!(snap_food.category_id, None);
    assert_eq!(
        snap_food.version, 2,
        "deleting a category must not bump item version"
    );
    assert_eq!(snap_food.updated_at, t3);

    // Каскадное удаление из shopping_category_memory и shopping_store_categories.
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "Корм")
            .await
            .expect("lookup"),
        None
    );
    let store_after = shopping::get_store(&mut conn, household.household_id, store.id)
        .await
        .expect("store after delete");
    assert_eq!(store_after.category_ids, vec![cat_other]);

    // Записываем новое правило памяти для «Корм» и выполняем undo_last:
    // undo мягко деградирует удалённый cat_pets в None и НЕ откатывает shopping_category_memory.
    shopping::remember_category(&mut conn, household.household_id, "Корм", cat_other, t3)
        .await
        .expect("remember new category");

    let undone = items::undo_last(&mut conn, household.household_id, &actor, food.id, t4)
        .await
        .expect("undo_last with deleted category");
    assert_eq!(undone.notes, None);
    assert_eq!(
        undone.category_id, None,
        "undo_last must degrade deleted category to None without FK failure"
    );
    assert_eq!(
        shopping::lookup_memory(&mut conn, household.household_id, "Корм")
            .await
            .expect("memory after undo"),
        Some(cat_other),
        "undo_last must not roll back shopping_category_memory"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_by_list_sorted_has_three_distinct_orders_and_flat_done_section() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let now = support::utc(2026, 12, 10, 15, 0);

    let mut conn = db.pool.acquire().await.expect("conn");
    let cats = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("categories");
    let cat0 = cats[0].id; // pos 0
    let cat1 = cats[1].id; // pos 1
    let cat_unconfigured =
        shopping::create_category(&mut conn, household.household_id, "Зоотовары", now)
            .await
            .expect("new category")
            .id; // pos 11

    let store = shopping::create_store(&mut conn, household.household_id, "Пятёрочка", now)
        .await
        .expect("store");
    // В магазине настроен порядок [cat1, cat0]; cat_unconfigured не входит в порядок магазина.
    shopping::set_store_order(
        &mut conn,
        household.household_id,
        store.id,
        &[cat1, cat0],
        now,
    )
    .await
    .expect("set store order");
    drop(conn);

    // Создаём открытые позиции так, чтобы Default, Category и Store дали 3 попарно различных порядка:
    // Default:  [Без отдела, Зоо, Кат0, Кат1]
    // Category: [Кат0, Кат1, Зоо, Без отдела]
    // Store:    [Кат1, Кат0, Зоо, Без отдела]
    let open_specs = [
        ("Без отдела", Field::Null),
        ("Зоо", Field::Value(cat_unconfigured)),
        ("Кат0", Field::Value(cat0)),
        ("Кат1", Field::Value(cat1)),
    ];
    for (title, cat) in open_specs {
        let mut item = support::new_item(household.shopping_list_id, title);
        item.category_id = cat;
        support::create_item(
            &db.pool,
            &household,
            household.shopping_list_id,
            &actor,
            item,
        )
        .await;
    }

    // Создаём выполненные («Куплено») в плоском порядке, намеренно ставя None и ненастроенный отдел
    // раньше настроенного (sc.position = 0).
    let done_specs = [
        ("Куплено без отдела", Field::Null),
        ("Куплено зоо", Field::Value(cat_unconfigured)),
        ("Куплено кат1", Field::Value(cat1)),
    ];
    for (idx, (title, cat)) in done_specs.into_iter().enumerate() {
        let mut item = support::new_item(household.shopping_list_id, title);
        item.category_id = cat;
        let created = support::create_item(
            &db.pool,
            &household,
            household.shopping_list_id,
            &actor,
            item,
        )
        .await;
        let mut conn = db.pool.acquire().await.expect("conn");
        items::complete(
            &mut conn,
            household.household_id,
            &actor,
            created.id,
            Some(created.version),
            "Europe/Moscow",
            now + Duration::seconds(i64::try_from(idx + 1).expect("idx")),
        )
        .await
        .expect("complete done item");
    }

    let mut conn = db.pool.acquire().await.expect("conn");
    let default_items = items::list_by_list_sorted(
        &mut conn,
        household.household_id,
        household.shopping_list_id,
        ShoppingSortMode::Default,
    )
    .await
    .expect("default");
    let category_items = items::list_by_list_sorted(
        &mut conn,
        household.household_id,
        household.shopping_list_id,
        ShoppingSortMode::Category,
    )
    .await
    .expect("category");
    let store_items = items::list_by_list_sorted(
        &mut conn,
        household.household_id,
        household.shopping_list_id,
        ShoppingSortMode::Store(store.id),
    )
    .await
    .expect("store");

    let titles = |list: &[tasklerq::domain::models::Item]| -> Vec<String> {
        list.iter().map(|i| i.title.clone()).collect()
    };

    let expected_done = ["Куплено без отдела", "Куплено зоо", "Куплено кат1"];
    let default_t = titles(&default_items);
    let category_t = titles(&category_items);
    let store_t = titles(&store_items);

    assert_eq!(
        default_t,
        [
            "Без отдела",
            "Зоо",
            "Кат0",
            "Кат1",
            expected_done[0],
            expected_done[1],
            expected_done[2]
        ]
    );
    assert_eq!(
        category_t,
        [
            "Кат0",
            "Кат1",
            "Зоо",
            "Без отдела",
            expected_done[0],
            expected_done[1],
            expected_done[2]
        ]
    );
    assert_eq!(
        store_t,
        [
            "Кат1",
            "Кат0",
            "Зоо",
            "Без отдела",
            expected_done[0],
            expected_done[1],
            expected_done[2]
        ]
    );
    assert_ne!(default_t, category_t);
    assert_ne!(default_t, store_t);
    assert_ne!(category_t, store_t);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rest_api_shopping_auth_limits_validation_and_item_patch_variants() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let now = support::utc(2026, 12, 10, 16, 0);

    let read_only = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let write_only = support::issue_token(&db.pool, household.household_id, &["ha:write"]).await;
    let rw_token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let foreign_rw =
        support::issue_token(&db.pool, foreign.household_id, &["ha:read", "ha:write"]).await;
    let app = app_at(&db.pool, now);

    // 1. 403 до 422: read-only на write-маршрутах с битым телом/невалидным UUID.
    for (method, uri, body) in [
        (Method::POST, "/api/v1/shopping/categories", "{bad"),
        (
            Method::PATCH,
            "/api/v1/shopping/categories/not-a-uuid",
            "{bad",
        ),
        (Method::DELETE, "/api/v1/shopping/categories/not-a-uuid", ""),
        (Method::PUT, "/api/v1/shopping/categories/order", "{bad"),
        (Method::POST, "/api/v1/shopping/stores", "{bad"),
        (Method::PATCH, "/api/v1/shopping/stores/not-a-uuid", "{bad"),
        (Method::DELETE, "/api/v1/shopping/stores/not-a-uuid", ""),
        (
            Method::PUT,
            "/api/v1/shopping/stores/not-a-uuid/order",
            "{bad",
        ),
        (Method::POST, "/api/v1/lists/not-a-uuid/items", "{bad"),
        (Method::PATCH, "/api/v1/items/not-a-uuid", "{bad"),
    ] {
        let (st, resp) = send_raw(
            &app,
            method.clone(),
            uri,
            Some(&read_only),
            Some("application/json"),
            body,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{method} {uri}: {resp}");
        assert_error_envelope(&resp, "forbidden");
    }

    // 403 до 422: write-only токен без ha:read на GET-маршрутах с невалидным UUID/query.
    for uri in [
        "/api/v1/lists/not-a-uuid/items?sort=weird",
        "/api/v1/shopping/categories",
        "/api/v1/shopping/stores",
    ] {
        let (st, resp) = support::request(&app, Method::GET, uri, Some(&write_only), None).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "GET {uri}: {resp}");
        assert_error_envelope(&resp, "forbidden");
    }

    // 2. Неизвестные поля во всех новых DTO и невалидный UUID в path -> 422.
    let (st, initial_cats) = support::request(
        &app,
        Method::GET,
        "/api/v1/shopping/categories",
        Some(&rw_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let cat_ids: Vec<String> = initial_cats["categories"]
        .as_array()
        .expect("categories")
        .iter()
        .map(|c| c["id"].as_str().expect("id").to_owned())
        .collect();

    let (st, store) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/stores",
        Some(&rw_token),
        Some(json!({"name": "Базовый магазин"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{store}");
    let store_id = store["id"].as_str().expect("store id").to_owned();

    for (method, uri, payload) in [
        (
            Method::POST,
            "/api/v1/shopping/categories".to_owned(),
            json!({"name": "Тест", "extra": 1}),
        ),
        (
            Method::PATCH,
            format!("/api/v1/shopping/categories/{}", cat_ids[0]),
            json!({"name": "Тест", "extra": 1}),
        ),
        (
            Method::PUT,
            "/api/v1/shopping/categories/order".to_owned(),
            json!({"category_ids": cat_ids, "extra": 1}),
        ),
        (
            Method::POST,
            "/api/v1/shopping/stores".to_owned(),
            json!({"name": "Тест", "extra": 1}),
        ),
        (
            Method::PATCH,
            format!("/api/v1/shopping/stores/{store_id}"),
            json!({"name": "Тест", "extra": 1}),
        ),
        (
            Method::PUT,
            format!("/api/v1/shopping/stores/{store_id}/order"),
            json!({"category_ids": [], "extra": 1}),
        ),
    ] {
        let (st, resp) =
            support::request(&app, method.clone(), &uri, Some(&rw_token), Some(payload)).await;
        assert_eq!(
            st,
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown field {method} {uri}: {resp}"
        );
        assert_error_envelope(&resp, "validation_error");
    }

    for (method, uri, payload) in [
        (
            Method::PATCH,
            "/api/v1/shopping/categories/not-a-uuid",
            Some(json!({"name": "X"})),
        ),
        (
            Method::DELETE,
            "/api/v1/shopping/categories/not-a-uuid",
            None,
        ),
        (
            Method::PATCH,
            "/api/v1/shopping/stores/not-a-uuid",
            Some(json!({"name": "X"})),
        ),
        (Method::DELETE, "/api/v1/shopping/stores/not-a-uuid", None),
        (
            Method::PUT,
            "/api/v1/shopping/stores/not-a-uuid/order",
            Some(json!({"category_ids": []})),
        ),
        (Method::GET, "/api/v1/lists/not-a-uuid/items", None),
        (
            Method::POST,
            "/api/v1/lists/not-a-uuid/items",
            Some(json!({"title": "X"})),
        ),
        (
            Method::PATCH,
            "/api/v1/items/not-a-uuid",
            Some(json!({"version": 1, "title": "X"})),
        ),
    ] {
        let (st, resp) =
            support::request(&app, method.clone(), uri, Some(&rw_token), payload).await;
        assert_eq!(
            st,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid uuid {method} {uri}: {resp}"
        );
        assert_error_envelope(&resp, "validation_error");
    }

    // 2b. Happy-path CRUD категорий/магазинов, PUT /categories/order (200), GET /stores (200)
    // и 404 на чужой store_id в PUT /stores/{id}/order.
    let (st, temp_cat) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/categories",
        Some(&rw_token),
        Some(json!({"name": "Временный отдел"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{temp_cat}");
    let temp_cat_id = temp_cat["id"].as_str().expect("temp cat id").to_owned();

    let (st, renamed_cat) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/shopping/categories/{temp_cat_id}"),
        Some(&rw_token),
        Some(json!({"name": "Переименованный отдел"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{renamed_cat}");
    assert_eq!(renamed_cat["name"], "Переименованный отдел");

    let mut reordered_ids = cat_ids.clone();
    reordered_ids.insert(0, temp_cat_id.clone());
    let (st, reordered_cats) = support::request(
        &app,
        Method::PUT,
        "/api/v1/shopping/categories/order",
        Some(&rw_token),
        Some(json!({"category_ids": reordered_ids})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reordered_cats}");
    assert_eq!(reordered_cats["categories"][0]["id"], temp_cat_id);

    let (st, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/shopping/categories/{temp_cat_id}"),
        Some(&rw_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);

    let (st, temp_store) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/stores",
        Some(&rw_token),
        Some(json!({"name": "Временный магазин"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{temp_store}");
    let temp_store_id = temp_store["id"].as_str().expect("temp store id").to_owned();

    let (st, renamed_store) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/shopping/stores/{temp_store_id}"),
        Some(&rw_token),
        Some(json!({"name": "Переименованный магазин"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{renamed_store}");
    assert_eq!(renamed_store["name"], "Переименованный магазин");

    let (st, stores_list) = support::request(
        &app,
        Method::GET,
        "/api/v1/shopping/stores",
        Some(&rw_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{stores_list}");
    assert_eq!(stores_list["stores"].as_array().expect("stores").len(), 2);

    let (st, _) = support::request(
        &app,
        Method::DELETE,
        &format!("/api/v1/shopping/stores/{temp_store_id}"),
        Some(&rw_token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);

    let (st, foreign_store_order) = support::request(
        &app,
        Method::PUT,
        &format!("/api/v1/shopping/stores/{store_id}/order"),
        Some(&foreign_rw),
        Some(json!({"category_ids": []})),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{foreign_store_order}");
    assert_error_envelope(&foreign_store_order, "not_found");

    // 3. PUT .../order: дубликаты / неполный / чужой набор -> 422, а category_ids: [] сбрасывает порядок магазина.
    let (st, foreign_cats) = support::request(
        &app,
        Method::GET,
        "/api/v1/shopping/categories",
        Some(&foreign_rw),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let foreign_cat_id = foreign_cats["categories"][0]["id"]
        .as_str()
        .expect("foreign cat id")
        .to_owned();

    let mut dup_all = cat_ids.clone();
    dup_all[0] = dup_all[1].clone();
    let mut with_foreign = cat_ids.clone();
    with_foreign[0] = foreign_cat_id.clone();

    for bad in [
        json!({"category_ids": dup_all}),
        json!({"category_ids": &cat_ids[1..]}),
        json!({"category_ids": with_foreign}),
    ] {
        let (st, resp) = support::request(
            &app,
            Method::PUT,
            "/api/v1/shopping/categories/order",
            Some(&rw_token),
            Some(bad),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
        assert_error_envelope(&resp, "validation_error");
    }

    for bad_store_order in [
        json!({"category_ids": [&cat_ids[0], &cat_ids[0]]}),
        json!({"category_ids": [&foreign_cat_id]}),
    ] {
        let (st, resp) = support::request(
            &app,
            Method::PUT,
            &format!("/api/v1/shopping/stores/{store_id}/order"),
            Some(&rw_token),
            Some(bad_store_order),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
        assert_error_envelope(&resp, "validation_error");
    }

    let (st, set_ord) = support::request(
        &app,
        Method::PUT,
        &format!("/api/v1/shopping/stores/{store_id}/order"),
        Some(&rw_token),
        Some(json!({"category_ids": [&cat_ids[1], &cat_ids[0]]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{set_ord}");
    assert_eq!(set_ord["category_ids"], json!([&cat_ids[1], &cat_ids[0]]));

    let (st, reset_ord) = support::request(
        &app,
        Method::PUT,
        &format!("/api/v1/shopping/stores/{store_id}/order"),
        Some(&rw_token),
        Some(json!({"category_ids": []})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reset_ord}");
    assert_eq!(reset_ord["category_ids"], json!([]));

    // 4. PATCH /api/v1/items/{id} со всеми 3 вариантами category_id:
    // Field::Value(uuid), Field::Missing (сохраняет отдел), Field::Null без смены title (очищает память).
    let (st, created_item) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.shopping_list_id),
        Some(&rw_token),
        Some(json!({"title": "Йогурт"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{created_item}");
    assert!(created_item["category_id"].is_null());
    let item_id = created_item["id"].as_str().expect("id").to_owned();

    // 4a. Field::Value(uuid)
    let (st, patched_val) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&rw_token),
        Some(json!({
            "version": 1,
            "category_id": cat_ids[1]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{patched_val}");
    assert_eq!(patched_val["category_id"], cat_ids[1]);
    assert_eq!(patched_val["version"], 2);

    // 4b. Field::Missing сохраняет отдел
    let (st, patched_missing) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&rw_token),
        Some(json!({
            "version": 2,
            "notes": "греческий"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{patched_missing}");
    assert_eq!(patched_missing["category_id"], cat_ids[1]);
    assert_eq!(patched_missing["version"], 3);

    // 4c. Field::Null без смены title снимает отдел и очищает память
    let (st, patched_null) = support::request(
        &app,
        Method::PATCH,
        &format!("/api/v1/items/{item_id}"),
        Some(&rw_token),
        Some(json!({
            "version": 3,
            "category_id": null
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{patched_null}");
    assert!(patched_null["category_id"].is_null());
    assert_eq!(patched_null["version"], 4);

    // Новая позиция «Йогурт» без category_id не получает отдел из памяти.
    let (st, yogurt_again) = support::request(
        &app,
        Method::POST,
        &format!("/api/v1/lists/{}/items", household.shopping_list_id),
        Some(&rw_token),
        Some(json!({"title": "йогурт"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{yogurt_again}");
    assert!(yogurt_again["category_id"].is_null());

    // 5. 409 на дубликат имени (без учёта регистра) и на превышение лимитов 50 категорий / 20 магазинов.
    let (st, dup_cat) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/categories",
        Some(&rw_token),
        Some(json!({"name": "ОВОЩИ И ФРУКТЫ"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{dup_cat}");
    assert_error_envelope(&dup_cat, "conflict");

    let (st, dup_store) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/stores",
        Some(&rw_token),
        Some(json!({"name": "базовый магазин"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{dup_store}");
    assert_error_envelope(&dup_store, "conflict");

    // Добиваем категории до MAX_SHOPPING_CATEGORIES (50; 11 уже есть).
    for idx in DEFAULT_SHOPPING_CATEGORIES.len()..MAX_SHOPPING_CATEGORIES {
        let (st, resp) = support::request(
            &app,
            Method::POST,
            "/api/v1/shopping/categories",
            Some(&rw_token),
            Some(json!({"name": format!("Отдел {idx}")})),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "cat #{idx}: {resp}");
    }
    let (st, over_cat) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/categories",
        Some(&rw_token),
        Some(json!({"name": "Отдел 51"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "51st category: {over_cat}");
    assert_error_envelope(&over_cat, "conflict");

    // Добиваем магазины до MAX_SHOPPING_STORES (20; 1 уже есть).
    for idx in 1..MAX_SHOPPING_STORES {
        let (st, resp) = support::request(
            &app,
            Method::POST,
            "/api/v1/shopping/stores",
            Some(&rw_token),
            Some(json!({"name": format!("Магазин {idx}")})),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "store #{idx}: {resp}");
    }
    let (st, over_store) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/stores",
        Some(&rw_token),
        Some(json!({"name": "Магазин 21"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "21st store: {over_store}");
    assert_error_envelope(&over_store, "conflict");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rest_api_list_items_sort_returns_three_distinct_orders_and_validates_params() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let now = support::utc(2026, 12, 10, 17, 0);

    let mut conn = db.pool.acquire().await.expect("conn");
    let checklist = lists::create(
        &mut conn,
        household.household_id,
        ListKind::Checklist,
        "Чеклист",
        now,
    )
    .await
    .expect("checklist");
    drop(conn);

    let token =
        support::issue_token(&db.pool, household.household_id, &["ha:read", "ha:write"]).await;
    let foreign_token =
        support::issue_token(&db.pool, foreign.household_id, &["ha:read", "ha:write"]).await;
    let app = app_at(&db.pool, now);

    let (st, cats_resp) = support::request(
        &app,
        Method::GET,
        "/api/v1/shopping/categories",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let cats = cats_resp["categories"].as_array().expect("categories");
    let cat0 = cats[0]["id"].as_str().expect("cat0").to_owned();
    let cat1 = cats[1]["id"].as_str().expect("cat1").to_owned();

    let (st, store) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/stores",
        Some(&token),
        Some(json!({"name": "Пятёрочка"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let store_id = store["id"].as_str().expect("store_id").to_owned();

    // Настраиваем порядок магазина [cat1, cat0], а затем создаём новый отдел «Зоотовары».
    let (st, _) = support::request(
        &app,
        Method::PUT,
        &format!("/api/v1/shopping/stores/{store_id}/order"),
        Some(&token),
        Some(json!({"category_ids": [&cat1, &cat0]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, new_cat) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/categories",
        Some(&token),
        Some(json!({"name": "Зоотовары"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let cat_new = new_cat["id"].as_str().expect("new cat").to_owned();

    // Чужой магазин для проверки 404.
    let (st, foreign_store) = support::request(
        &app,
        Method::POST,
        "/api/v1/shopping/stores",
        Some(&foreign_token),
        Some(json!({"name": "Чужой"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let foreign_store_id = foreign_store["id"]
        .as_str()
        .expect("foreign store")
        .to_owned();

    // Добавляем 4 позиции: [Губки (None), Корм (cat_new), Яблоки (cat0), Молоко (cat1)].
    for payload in [
        json!({"title": "Губки", "category_id": null}),
        json!({"title": "Корм", "category_id": cat_new}),
        json!({"title": "Яблоки", "category_id": cat0}),
        json!({"title": "Молоко", "category_id": cat1}),
    ] {
        let (st, resp) = support::request(
            &app,
            Method::POST,
            &format!("/api/v1/lists/{}/items", household.shopping_list_id),
            Some(&token),
            Some(payload),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{resp}");
    }

    // Явные ?sort=default, ?sort=category, ?sort=store&store_id=... дают 3 попарно различных порядка.
    let (st, resp_default) = support::request(
        &app,
        Method::GET,
        &format!(
            "/api/v1/lists/{}/items?sort=default",
            household.shopping_list_id
        ),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp_default}");
    let default_order = item_titles(&resp_default);
    assert_eq!(default_order, vec!["Губки", "Корм", "Яблоки", "Молоко"]);

    let (st, resp_category) = support::request(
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
    assert_eq!(st, StatusCode::OK, "{resp_category}");
    let category_order = item_titles(&resp_category);
    assert_eq!(category_order, vec!["Яблоки", "Молоко", "Корм", "Губки"]);

    let (st, resp_store) = support::request(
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
    assert_eq!(st, StatusCode::OK, "{resp_store}");
    let store_order = item_titles(&resp_store);
    // Новый/ненастроенный отдел «Зоотовары» («Корм») идёт после настроенных и перед «Без категории» («Губки»).
    assert_eq!(store_order, vec!["Молоко", "Яблоки", "Корм", "Губки"]);
    assert_ne!(default_order, category_order);
    assert_ne!(default_order, store_order);
    assert_ne!(category_order, store_order);

    // 422 на не-Shopping (Checklist, Tasks, Events), невалидный sort, sort=store без store_id,
    // store_id при sort != store, дубликат query-параметра.
    for uri in [
        format!("/api/v1/lists/{}/items?sort=category", checklist.id),
        format!(
            "/api/v1/lists/{}/items?sort=store&store_id={store_id}",
            checklist.id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=category",
            household.tasks_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=category",
            household.events_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=invalid",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=store",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=default&store_id={store_id}",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=category&store_id={store_id}",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?store_id={store_id}",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=default&sort=category",
            household.shopping_list_id
        ),
        format!(
            "/api/v1/lists/{}/items?sort=store&store_id={store_id}&store_id={store_id}",
            household.shopping_list_id
        ),
    ] {
        let (st, resp) = support::request(&app, Method::GET, &uri, Some(&token), None).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "GET {uri}: {resp}");
        assert_error_envelope(&resp, "validation_error");
    }

    // 404 на чужой и несуществующий store_id.
    for bad_store in [foreign_store_id, Uuid::now_v7().to_string()] {
        let (st, resp) = support::request(
            &app,
            Method::GET,
            &format!(
                "/api/v1/lists/{}/items?sort=store&store_id={bad_store}",
                household.shopping_list_id
            ),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "store={bad_store}: {resp}");
        assert_error_envelope(&resp, "not_found");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_export_includes_shopping_data_and_isolates_foreign_household() {
    let db = support::db().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let now = support::utc(2026, 12, 10, 18, 0);

    let mut conn = db.pool.acquire().await.expect("conn");
    let custom_cat = shopping::create_category(&mut conn, household.household_id, "Зоотовары", now)
        .await
        .expect("custom cat");
    let own_cats = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("own cats");
    let store = shopping::create_store(&mut conn, household.household_id, "Пятёрочка", now)
        .await
        .expect("own store");
    let expected_store_order = vec![custom_cat.id, own_cats[0].id];
    shopping::set_store_order(
        &mut conn,
        household.household_id,
        store.id,
        &expected_store_order,
        now,
    )
    .await
    .expect("own store order");

    // Данные чужого household не должны попасть в выгрузку.
    let foreign_cat =
        shopping::create_category(&mut conn, foreign.household_id, "Чужой отдел", now)
            .await
            .expect("foreign cat");
    let foreign_store =
        shopping::create_store(&mut conn, foreign.household_id, "Чужой магазин", now)
            .await
            .expect("foreign store");
    shopping::set_store_order(
        &mut conn,
        foreign.household_id,
        foreign_store.id,
        &[foreign_cat.id],
        now,
    )
    .await
    .expect("foreign store order");
    drop(conn);

    let mut own_item = support::new_item(household.shopping_list_id, "Корм для кота");
    own_item.category_id = Field::Value(custom_cat.id);
    let own_item = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &household.owner(),
        own_item,
    )
    .await;

    let mut foreign_item = support::new_item(foreign.shopping_list_id, "Чужой товар");
    foreign_item.category_id = Field::Value(foreign_cat.id);
    let foreign_item = support::create_item(
        &db.pool,
        &foreign,
        foreign.shopping_list_id,
        &foreign.owner(),
        foreign_item,
    )
    .await;

    let exported = admin::export(
        &db.pool,
        TenancyMode::Multi,
        Some(household.household_id),
        now,
    )
    .await
    .expect("admin export");

    assert_eq!(exported.shopping_categories.len(), 12);
    assert!(
        exported
            .shopping_categories
            .iter()
            .any(|c| c.id == custom_cat.id && c.name == "Зоотовары")
    );
    assert!(
        !exported
            .shopping_categories
            .iter()
            .any(|c| c.id == foreign_cat.id)
    );

    assert_eq!(exported.shopping_stores.len(), 1);
    assert_eq!(exported.shopping_stores[0].id, store.id);
    assert_eq!(exported.shopping_stores[0].name, "Пятёрочка");
    assert_eq!(
        exported.shopping_stores[0].category_ids,
        expected_store_order
    );

    assert_eq!(exported.shopping_category_memory.len(), 1);
    assert_eq!(
        exported.shopping_category_memory[0].normalized_title,
        "корм для кота"
    );
    assert_eq!(
        exported.shopping_category_memory[0].category_id,
        custom_cat.id
    );

    assert_eq!(exported.items.len(), 1);
    assert!(!exported.items.iter().any(|i| i.item.id == foreign_item.id));
    let exported_item = exported
        .items
        .iter()
        .find(|i| i.item.id == own_item.id)
        .expect("own item in export");
    assert_eq!(exported_item.item.category_id, Some(custom_cat.id));

    // Проверяем также JSON-представление выгрузки.
    let json_export = serde_json::to_value(&exported).expect("serialize export");
    assert_eq!(
        json_export["shopping_categories"]
            .as_array()
            .expect("shopping_categories")
            .len(),
        12
    );
    assert_eq!(
        json_export["shopping_stores"][0]["category_ids"],
        json!(expected_store_order)
    );
    assert_eq!(
        json_export["shopping_category_memory"][0]["normalized_title"],
        "корм для кота"
    );
    assert_eq!(json_export["items"].as_array().expect("items").len(), 1);
    assert_eq!(
        json_export["items"][0]["category_id"],
        custom_cat.id.to_string()
    );
    let rendered = json_export.to_string();
    for forbidden in [
        "Чужой отдел",
        "Чужой магазин",
        "Чужой товар",
        "чужой товар",
        &foreign_cat.id.to_string(),
        &foreign_store.id.to_string(),
        &foreign_item.id.to_string(),
    ] {
        assert!(
            !rendered.contains(forbidden),
            "export JSON must not leak foreign token {forbidden:?}"
        );
    }
}
