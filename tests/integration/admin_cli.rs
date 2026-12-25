//! Задача 8.7: административный CLI через настоящий бинарник.
//!
//! Каждый тест получает отдельную базу на общем контейнере: счётчики очередей
//! и выгрузка не зависят от строк, созданных параллельными тестами.

use crate::support;

use std::process::{Output, Stdio};

use axum::http::{Method, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Utc;
use serde_json::Value;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tasklerq::admin_console::codes::{self, Purpose};
use tasklerq::auth::tokens::{SCOPES, hash_token};
use tasklerq::config::{SecretKey, SecretString};
use tasklerq::settings as settings_api;
use tasklerq::settings::crypto::{KeyId, SecretCipher, SecretContext, SecretError, key_id};
use tasklerq::storage::migrations;
use tasklerq::storage::repositories::invites;
use tasklerq::storage::repositories::settings as settings_repository;
use tokio::process::Command;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct CliDatabase {
    url: String,
    pool: sqlx::PgPool,
}

async fn cli_database() -> CliDatabase {
    let name = format!("cli_admin_{}", Uuid::now_v7().simple());
    support::create_database(&name).await;
    let url = support::database_url_for(&name).await;
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("the CLI database should accept connections");
    migrations::run(&pool)
        .await
        .expect("migrations should apply");
    CliDatabase { url, pool }
}

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tasklerq"))
}

async fn run(url: &str, args: &[&str]) -> Output {
    bin()
        .env("DATABASE_URL", url)
        .env("RUST_LOG", "error")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .expect("the CLI should run")
}

async fn run_with_tenancy(url: &str, mode: &str, args: &[&str]) -> Output {
    bin()
        .env("DATABASE_URL", url)
        .env("TENANCY_MODE", mode)
        .env("RUST_LOG", "error")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .expect("the CLI should run")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf8")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("utf8")
}

fn field(text: &str, name: &str) -> String {
    text.lines()
        .find_map(|line| line.strip_prefix(&format!("{name}: ")))
        .unwrap_or_else(|| panic!("missing {name} in:\n{text}"))
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_create_help_lists_every_supported_scope() {
    let output = bin()
        .args(["admin", "token", "create", "--help"])
        .output()
        .await
        .expect("the CLI should run");
    assert!(output.status.success(), "{output:?}");
    let help = stdout(&output);

    for scope in SCOPES {
        assert!(
            help.contains(scope),
            "the help must list the supported scope {scope}:\n{help}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_list_shows_members_timezone_and_no_secrets() {
    let db = cli_database().await;

    let created = run(
        &db.url,
        &[
            "admin",
            "household",
            "create",
            "--name",
            "Семья CLI",
            "--timezone",
            "Asia/Yekaterinburg",
        ],
    )
    .await;
    assert!(created.status.success(), "{created:?}");
    let household_id = field(&stdout(&created), "id");

    let owner = run(
        &db.url,
        &[
            "admin",
            "user",
            "add",
            "--household",
            &household_id,
            "--telegram-id",
            "123456789",
            "--role",
            "owner",
            "--name",
            "Алексей",
        ],
    )
    .await;
    assert!(owner.status.success(), "{owner:?}");

    let listed = run(&db.url, &["admin", "household", "list"]).await;
    assert!(listed.status.success(), "{listed:?}");
    let text = stdout(&listed);

    let line = text
        .lines()
        .find(|line| line.starts_with(&household_id))
        .unwrap_or_else(|| panic!("household {household_id} missing:\n{text}"));
    let columns: Vec<&str> = line.split('\t').collect();
    assert_eq!(
        columns.len(),
        8,
        "id, name, timezone, owner, members, open tasks, active tokens, created_at"
    );
    assert_eq!(columns[1], "Семья CLI");
    assert_eq!(columns[2], "Asia/Yekaterinburg");
    assert_eq!(columns[3], "123456789", "owner Telegram id");
    assert_eq!(columns[4], "1", "one active member");
    assert_eq!(columns[5], "0", "no open tasks");
    assert_eq!(columns[6], "0", "no active tokens");
    assert!(!columns[7].is_empty(), "creation date is printed");

    for forbidden in ["token_hash", "tlq_", "secret", "password"] {
        assert!(
            !text.to_lowercase().contains(forbidden),
            "household list must not contain {forbidden}:\n{text}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_create_in_single_mode_rejects_a_second_household() {
    let db = cli_database().await;

    let first = run_with_tenancy(
        &db.url,
        "single",
        &["admin", "household", "create", "--name", "Первая"],
    )
    .await;
    assert!(first.status.success(), "{first:?}");

    let second = run_with_tenancy(
        &db.url,
        "single",
        &[
            "admin",
            "household",
            "create",
            "--name",
            "Вторая",
            "--owner-telegram-id",
            "222222222",
            "--owner-name",
            "Второй",
        ],
    )
    .await;
    assert!(!second.status.success(), "{second:?}");
    let combined = format!("{}{}", stdout(&second), stderr(&second));
    assert!(
        combined.contains("409"),
        "the CLI should report a 409 conflict:\n{combined}"
    );

    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM households")
        .fetch_one(&db.pool)
        .await
        .expect("count");
    assert_eq!(count, 1);
    let owners: i64 =
        sqlx::query_scalar("SELECT count(*) FROM users WHERE telegram_user_id = 222222222")
            .fetch_one(&db.pool)
            .await
            .expect("owner count");
    assert_eq!(owners, 0, "the rejected owner must not be created");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_create_in_multi_mode_allows_a_second_household() {
    let db = cli_database().await;

    for name in ["Первая", "Вторая"] {
        let output = run_with_tenancy(
            &db.url,
            "multi",
            &["admin", "household", "create", "--name", name],
        )
        .await;
        assert!(output.status.success(), "{output:?}");
    }

    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM households")
        .fetch_one(&db.pool)
        .await
        .expect("count");
    assert_eq!(count, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_create_with_owner_creates_owner_and_default_lists() {
    let db = cli_database().await;

    let output = run(
        &db.url,
        &[
            "admin",
            "household",
            "create",
            "--name",
            "Семья с владельцем",
            "--timezone",
            "Asia/Yekaterinburg",
            "--owner-telegram-id",
            "123456789",
            "--owner-name",
            "Алексей",
        ],
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    let text = stdout(&output);
    let household_id = field(&text, "id");
    let household_id = Uuid::parse_str(&household_id).expect("household id");
    assert_eq!(field(&text, "name"), "Семья с владельцем");
    assert_eq!(field(&text, "timezone"), "Asia/Yekaterinburg");
    assert_eq!(field(&text, "owner"), "123456789");

    let lists: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM lists WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household_id)
    .fetch_one(&db.pool)
    .await
    .expect("lists");
    assert_eq!(lists, 3, "all three default lists are created");

    let users: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT telegram_user_id, role::text, display_name FROM users
         WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household_id)
    .fetch_all(&db.pool)
    .await
    .expect("users");
    assert_eq!(users.len(), 1, "exactly one owner is created");
    assert_eq!(users[0].0, 123456789);
    assert_eq!(users[0].1, "owner");
    assert_eq!(users[0].2, "Алексей");

    let chat_ids: Vec<i64> =
        sqlx::query_scalar("SELECT telegram_chat_id FROM users WHERE household_id = $1")
            .bind(household_id)
            .fetch_all(&db.pool)
            .await
            .expect("chat ids");
    assert_eq!(
        chat_ids,
        vec![123456789],
        "the private chat id equals the Telegram id"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_create_with_owner_audits_as_a_system_action() {
    let db = cli_database().await;

    let output = run(
        &db.url,
        &[
            "admin",
            "household",
            "create",
            "--name",
            "Семья с владельцем",
            "--timezone",
            "Asia/Yekaterinburg",
            "--owner-telegram-id",
            "123456789",
            "--owner-name",
            "Алексей",
        ],
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    let household_id = Uuid::parse_str(&field(&stdout(&output), "id")).expect("household id");

    let (actor_type, actor_user_id, payload): (String, Option<Uuid>, Value) = sqlx::query_as(
        "SELECT actor_type::text, actor_user_id, payload FROM audit_events
         WHERE household_id = $1 AND event_type = 'household_created'",
    )
    .bind(household_id)
    .fetch_one(&db.pool)
    .await
    .expect("household_created event");
    assert_eq!(
        actor_type, "system",
        "the CLI initiator is the administrator"
    );
    assert_eq!(actor_user_id, None);
    assert_eq!(payload["household_name"], "Семья с владельцем");
    assert_eq!(payload["timezone"], "Asia/Yekaterinburg");
    assert_eq!(payload["display_name"], "Алексей");
    assert_eq!(payload["role"], "owner");
    assert!(payload["user_id"].is_string(), "the owner id is recorded");
    assert!(
        payload.get("actor_name").is_none(),
        "a system action must not pose as the owner"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_create_with_owner_requires_a_telegram_id() {
    let output = bin()
        .args([
            "admin",
            "household",
            "create",
            "--name",
            "Без ID",
            "--owner-name",
            "Алексей",
        ])
        .output()
        .await
        .expect("the CLI should run");

    assert!(!output.status.success(), "{output:?}");
    let combined = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        combined.contains("--owner-telegram-id"),
        "the owner name requires an owner Telegram id:\n{combined}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_create_rejects_a_non_positive_owner_telegram_id() {
    let output = bin()
        .args([
            "admin",
            "household",
            "create",
            "--name",
            "Нулевой ID",
            "--owner-telegram-id",
            "0",
        ])
        .output()
        .await
        .expect("the CLI should run");

    assert!(!output.status.success(), "{output:?}");
    let combined = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        combined.contains("--owner-telegram-id"),
        "the Telegram id must be positive:\n{combined}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_create_with_owner_rejects_a_telegram_id_from_another_household() {
    let db = cli_database().await;
    let telegram_id = "555555555";

    let first = run_with_tenancy(
        &db.url,
        "multi",
        &[
            "admin",
            "household",
            "create",
            "--name",
            "Первая",
            "--owner-telegram-id",
            telegram_id,
            "--owner-name",
            "Первый",
        ],
    )
    .await;
    assert!(first.status.success(), "{first:?}");

    let second = run_with_tenancy(
        &db.url,
        "multi",
        &[
            "admin",
            "household",
            "create",
            "--name",
            "Вторая",
            "--owner-telegram-id",
            telegram_id,
            "--owner-name",
            "Второй",
        ],
    )
    .await;
    assert!(!second.status.success(), "{second:?}");
    let combined = format!("{}{}", stdout(&second), stderr(&second));
    assert!(
        combined.contains("409"),
        "an occupied Telegram id is a conflict:\n{combined}"
    );

    let households: i64 = sqlx::query_scalar("SELECT count(*) FROM households")
        .fetch_one(&db.pool)
        .await
        .expect("households");
    assert_eq!(households, 1, "the failed command creates nothing");
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE telegram_user_id = $1")
        .bind(telegram_id.parse::<i64>().expect("id"))
        .fetch_one(&db.pool)
        .await
        .expect("users");
    assert_eq!(users, 1, "the existing owner is unchanged");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_create_with_owner_rolls_back_when_the_owner_is_invalid() {
    let db = cli_database().await;
    let long_name = "я".repeat(65);

    let output = run(
        &db.url,
        &[
            "admin",
            "household",
            "create",
            "--name",
            "Откат",
            "--owner-telegram-id",
            "777777777",
            "--owner-name",
            &long_name,
        ],
    )
    .await;
    assert!(!output.status.success(), "{output:?}");
    let combined = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        combined.contains("422"),
        "an invalid owner name is a validation error:\n{combined}"
    );

    let households: i64 = sqlx::query_scalar("SELECT count(*) FROM households")
        .fetch_one(&db.pool)
        .await
        .expect("households");
    assert_eq!(
        households, 0,
        "the household inserted before the owner is rolled back"
    );
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&db.pool)
        .await
        .expect("users");
    assert_eq!(users, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_create_without_owner_prints_the_add_user_hint() {
    let db = cli_database().await;

    let output = run(
        &db.url,
        &["admin", "household", "create", "--name", "Без владельца"],
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    let text = stdout(&output);
    let household_id = field(&text, "id");
    let expected = format!(
        "tasklerq admin user add --telegram-id <id> --role owner --household {household_id}"
    );
    assert!(
        text.lines().any(|line| line == expected),
        "the CLI should print the owner hint:\n{text}"
    );
}

/// Telegram ID пользователя всегда положителен: `admin user add` отклоняет
/// `0` и отрицательный ID ошибкой валидации и ничего не записывает.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_add_rejects_a_non_positive_telegram_id() {
    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;
    let household_id = household.household_id.to_string();

    for telegram_id in ["0", "-5"] {
        let id_arg = format!("--telegram-id={telegram_id}");
        let output = run(
            &db.url,
            &[
                "admin",
                "user",
                "add",
                "--household",
                &household_id,
                &id_arg,
                "--role",
                "member",
            ],
        )
        .await;
        assert!(
            !output.status.success(),
            "`{telegram_id}` is not a Telegram id: {output:?}"
        );
        let combined = format!("{}{}", stdout(&output), stderr(&output));
        assert!(
            combined.contains("422"),
            "`{telegram_id}` is a validation error:\n{combined}"
        );
        assert!(
            combined.contains("telegram id"),
            "the refusal names the Telegram id:\n{combined}"
        );

        let created: i64 =
            sqlx::query_scalar("SELECT count(*) FROM users WHERE telegram_user_id = $1")
                .bind(telegram_id.parse::<i64>().expect("id"))
                .fetch_one(&db.pool)
                .await
                .expect("user count");
        assert_eq!(created, 0, "`{telegram_id}` must not create a member");
    }
}

/// Домен отклоняет владельца с неположительным Telegram ID до записи:
/// household и участник не создаются, даже если CLI обошел бы проверку clap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_create_with_owner_rejects_a_non_positive_telegram_id_in_the_domain() {
    let db = cli_database().await;

    let refused = tasklerq::admin::create_household_with_owner(
        &db.pool,
        tasklerq::config::TenancyMode::Multi,
        "Нулевой ID",
        "Europe/Moscow",
        0,
        Some("Владелец"),
        Utc::now(),
    )
    .await;
    assert!(
        matches!(
            refused,
            Err(tasklerq::domain::error::DomainError::Validation(_))
        ),
        "a non-positive owner id is a validation error: {refused:?}"
    );

    let households: i64 = sqlx::query_scalar("SELECT count(*) FROM households")
        .fetch_one(&db.pool)
        .await
        .expect("households");
    assert_eq!(households, 0, "the refused household is not created");
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&db.pool)
        .await
        .expect("users");
    assert_eq!(users, 0, "the refused owner is not created");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_delete_revokes_access_and_records_a_system_audit() {
    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;
    let app = support::app(&db.pool);
    let token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let now = Utc::now();
    let mut tx = db.pool.begin().await.expect("tx");
    let invite = invites::create(&mut tx, household.household_id, &household.owner(), now)
        .await
        .expect("invite");
    tx.commit().await.expect("commit");

    let household_id = household.household_id.to_string();
    let output = run(
        &db.url,
        &[
            "admin",
            "household",
            "delete",
            "--household",
            &household_id,
            "--yes",
        ],
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    let text = stdout(&output);
    assert_eq!(field(&text, "id"), household_id);
    assert_eq!(field(&text, "members"), "2");
    assert_eq!(field(&text, "revoked_tokens"), "1");
    assert_eq!(field(&text, "revoked_invites"), "1");
    assert!(!text.contains(&token), "the token value is not printed");

    let (deleted_at,): (Option<chrono::DateTime<Utc>>,) =
        sqlx::query_as("SELECT deleted_at FROM households WHERE id = $1")
            .bind(household.household_id)
            .fetch_one(&db.pool)
            .await
            .expect("household row");
    assert!(deleted_at.is_some());
    let active_members: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM users WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("active members");
    assert_eq!(active_members, 0, "all members are marked deleted");
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE household_id = $1")
        .bind(household.household_id)
        .fetch_one(&db.pool)
        .await
        .expect("members");
    assert_eq!(members, 2, "the rows stay until retention");
    let (token_revoked,): (Option<chrono::DateTime<Utc>>,) =
        sqlx::query_as("SELECT revoked_at FROM api_tokens WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_one(&db.pool)
            .await
            .expect("token");
    assert!(token_revoked.is_some());
    let (invite_revoked,): (Option<chrono::DateTime<Utc>>,) =
        sqlx::query_as("SELECT revoked_at FROM invites WHERE id = $1")
            .bind(invite.invite.id)
            .fetch_one(&db.pool)
            .await
            .expect("invite");
    assert!(invite_revoked.is_some());

    let (actor_type, actor_user_id, payload): (String, Option<Uuid>, Value) = sqlx::query_as(
        "SELECT actor_type::text, actor_user_id, payload
         FROM audit_events
         WHERE household_id = $1 AND event_type::text = 'household_deleted'
         ORDER BY created_at DESC, id DESC
         LIMIT 1",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("household_deleted audit");
    assert_eq!(actor_type, "system");
    assert_eq!(actor_user_id, None);
    assert_eq!(payload["members"].as_u64(), Some(2));
    assert_eq!(payload["revoked_tokens"].as_u64(), Some(1));
    assert_eq!(payload["revoked_invites"].as_u64(), Some(1));
    assert!(
        payload.get("actor_name").is_none(),
        "a system actor has no display name"
    );

    let (status, _) =
        support::request(&app, Method::GET, "/api/v1/household", Some(&token), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_delete_without_yes_in_non_interactive_mode_changes_nothing() {
    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;
    let _token = support::issue_token(&db.pool, household.household_id, &["ha:read"]).await;
    let now = Utc::now();
    let mut tx = db.pool.begin().await.expect("tx");
    let invite = invites::create(&mut tx, household.household_id, &household.owner(), now)
        .await
        .expect("invite");
    tx.commit().await.expect("commit");

    let household_id = household.household_id.to_string();
    let output = run(
        &db.url,
        &["admin", "household", "delete", "--household", &household_id],
    )
    .await;
    assert!(!output.status.success(), "{output:?}");
    let combined = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        combined.contains("--yes"),
        "the CLI asks for --yes without a terminal:\n{combined}"
    );

    let (deleted_at,): (Option<chrono::DateTime<Utc>>,) =
        sqlx::query_as("SELECT deleted_at FROM households WHERE id = $1")
            .bind(household.household_id)
            .fetch_one(&db.pool)
            .await
            .expect("household row");
    assert!(deleted_at.is_none());
    let active_members: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM users WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("active members");
    assert_eq!(active_members, 2);
    let (token_revoked,): (Option<chrono::DateTime<Utc>>,) =
        sqlx::query_as("SELECT revoked_at FROM api_tokens WHERE household_id = $1")
            .bind(household.household_id)
            .fetch_one(&db.pool)
            .await
            .expect("token");
    assert!(token_revoked.is_none());
    let (invite_revoked,): (Option<chrono::DateTime<Utc>>,) =
        sqlx::query_as("SELECT revoked_at FROM invites WHERE id = $1")
            .bind(invite.invite.id)
            .fetch_one(&db.pool)
            .await
            .expect("invite");
    assert!(invite_revoked.is_none());
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events
         WHERE household_id = $1 AND event_type::text = 'household_deleted'",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("audit count");
    assert_eq!(audits, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_delete_reports_not_found_for_deleted_and_unknown_households() {
    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;
    let household_id = household.household_id.to_string();

    let first = run(
        &db.url,
        &[
            "admin",
            "household",
            "delete",
            "--household",
            &household_id,
            "--yes",
        ],
    )
    .await;
    assert!(first.status.success(), "{first:?}");

    let again = run(
        &db.url,
        &[
            "admin",
            "household",
            "delete",
            "--household",
            &household_id,
            "--yes",
        ],
    )
    .await;
    assert!(!again.status.success(), "{again:?}");
    let combined = format!("{}{}", stdout(&again), stderr(&again));
    assert!(
        combined.contains("404"),
        "a second delete reports not found:\n{combined}"
    );

    let unknown = Uuid::now_v7().to_string();
    let missing = run(
        &db.url,
        &[
            "admin",
            "household",
            "delete",
            "--household",
            &unknown,
            "--yes",
        ],
    )
    .await;
    assert!(!missing.status.success(), "{missing:?}");
    let combined = format!("{}{}", stdout(&missing), stderr(&missing));
    assert!(
        combined.contains("404"),
        "an unknown household reports not found:\n{combined}"
    );

    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE event_type::text = 'household_deleted'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("audit count");
    assert_eq!(audits, 1, "failed deletions write no audit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_list_shows_owner_open_tasks_and_active_tokens_without_secrets() {
    let db = cli_database().await;
    let ours = support::create_household(&db.pool).await;
    let owner_telegram_id: i64 =
        sqlx::query_scalar("SELECT telegram_user_id FROM users WHERE id = $1")
            .bind(ours.owner_id)
            .fetch_one(&db.pool)
            .await
            .expect("owner telegram id");

    let other = run_with_tenancy(
        &db.url,
        "multi",
        &[
            "admin",
            "household",
            "create",
            "--name",
            "Без владельца",
            "--timezone",
            "Asia/Yekaterinburg",
        ],
    )
    .await;
    assert!(other.status.success(), "{other:?}");
    let other_id = Uuid::parse_str(&field(&stdout(&other), "id")).expect("other id");
    let other_tasks: Uuid = sqlx::query_scalar(
        "SELECT id FROM lists WHERE household_id = $1 AND kind = 'tasks' AND deleted_at IS NULL",
    )
    .bind(other_id)
    .fetch_one(&db.pool)
    .await
    .expect("other tasks list");

    let now = Utc::now();
    let insert_item = |list_id: Uuid, title: &'static str, status: &'static str, deleted: bool| {
        let pool = db.pool.clone();
        let household_id = if list_id == other_tasks {
            other_id
        } else {
            ours.household_id
        };
        async move {
            sqlx::query(
                "INSERT INTO items (id, household_id, list_id, title, status, completed_at,
                                    deleted_at, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5::item_status,
                         CASE WHEN $5 = 'done' THEN now() ELSE NULL END,
                         CASE WHEN $6 THEN now() ELSE NULL END, $7, $7)",
            )
            .bind(Uuid::now_v7())
            .bind(household_id)
            .bind(list_id)
            .bind(title)
            .bind(status)
            .bind(deleted)
            .bind(now)
            .execute(&pool)
            .await
            .expect("item");
        }
    };

    // Открытая задача, выполненная и удалённая задачи, открытая покупка.
    insert_item(
        ours.tasks_list_id,
        "СЕКРЕТНАЯ ЗАДАЧА ОТКРЫТАЯ",
        "open",
        false,
    )
    .await;
    insert_item(
        ours.tasks_list_id,
        "СЕКРЕТНАЯ ЗАДАЧА ВЫПОЛНЕННАЯ",
        "done",
        false,
    )
    .await;
    insert_item(
        ours.tasks_list_id,
        "СЕКРЕТНАЯ ЗАДАЧА УДАЛЁННАЯ",
        "open",
        true,
    )
    .await;
    insert_item(ours.shopping_list_id, "СЕКРЕТНАЯ ПОКУПКА", "open", false).await;
    insert_item(other_tasks, "ЧУЖАЯ ОТКРЫТАЯ 1", "open", false).await;
    insert_item(other_tasks, "ЧУЖАЯ ОТКРЫТАЯ 2", "open", false).await;
    insert_item(other_tasks, "ЧУЖАЯ ВЫПОЛНЕННАЯ", "done", false).await;

    let active = support::issue_token(&db.pool, ours.household_id, &["ha:read"]).await;
    let revoked = support::issue_token(&db.pool, ours.household_id, &["ha:read"]).await;
    sqlx::query("UPDATE api_tokens SET revoked_at = now() WHERE token_hash = $1")
        .bind(hash_token(&revoked))
        .execute(&db.pool)
        .await
        .expect("revoke token");
    let expired = support::issue_token(&db.pool, ours.household_id, &["ha:read"]).await;
    sqlx::query(
        "UPDATE api_tokens SET expires_at = now() - interval '1 day' WHERE token_hash = $1",
    )
    .bind(hash_token(&expired))
    .execute(&db.pool)
    .await
    .expect("expire token");
    let other_active = support::issue_token(&db.pool, other_id, &["ha:read"]).await;

    let listed = run(&db.url, &["admin", "household", "list"]).await;
    assert!(listed.status.success(), "{listed:?}");
    let text = stdout(&listed);

    let line = |id: Uuid| -> Vec<String> {
        let id = id.to_string();
        text.lines()
            .find(|line| line.starts_with(&id))
            .unwrap_or_else(|| panic!("household {id} missing:\n{text}"))
            .split('\t')
            .map(str::to_owned)
            .collect()
    };

    let ours_columns = line(ours.household_id);
    assert_eq!(
        ours_columns.len(),
        8,
        "id, name, timezone, owner, members, open tasks, active tokens, created_at"
    );
    assert_eq!(ours_columns[0], ours.household_id.to_string());
    assert_eq!(ours_columns[2], "Europe/Moscow");
    assert_eq!(ours_columns[3], owner_telegram_id.to_string());
    assert_eq!(ours_columns[4], "2", "the owner and the member");
    assert_eq!(ours_columns[5], "1", "only the open task is counted");
    assert_eq!(
        ours_columns[6], "1",
        "revoked and expired tokens are not counted"
    );
    assert!(!ours_columns[7].is_empty(), "creation date is printed");

    let other_columns = line(other_id);
    assert_eq!(other_columns.len(), 8);
    assert_eq!(other_columns[1], "Без владельца");
    assert_eq!(other_columns[2], "Asia/Yekaterinburg");
    assert_eq!(other_columns[3], "-", "a household without owner shows -");
    assert_eq!(other_columns[4], "0");
    assert_eq!(other_columns[5], "2", "the completed task is not counted");
    assert_eq!(other_columns[6], "1");
    assert!(!other_columns[7].is_empty());

    for forbidden in [
        "СЕКРЕТНАЯ ЗАДАЧА",
        "СЕКРЕТНАЯ ПОКУПКА",
        "ЧУЖАЯ ОТКРЫТАЯ",
        "ЧУЖАЯ ВЫПОЛНЕННАЯ",
        "test token",
        "tlq_",
        active.as_str(),
        revoked.as_str(),
        expired.as_str(),
        other_active.as_str(),
    ] {
        assert!(
            !text.contains(forbidden),
            "household list must not contain {forbidden}:\n{text}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_stats_counts_statuses_without_payload_content() {
    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;
    let now = Utc::now();

    for (update_id, status, available_at) in [
        (1_i64, "pending", now - chrono::Duration::seconds(90)),
        (2, "pending", now),
        (3, "processed", now),
        (4, "dead", now),
    ] {
        sqlx::query(
            "INSERT INTO telegram_updates
                 (update_id, payload, status, available_at, received_at)
             VALUES ($1, '{\"message\":{\"text\":\"PAYLOAD-SECRET-CONTENT\"}}'::jsonb,
                     $2::update_status, $3, $3)",
        )
        .bind(update_id)
        .bind(status)
        .bind(available_at)
        .execute(&db.pool)
        .await
        .expect("telegram update");
    }

    for (status, kind) in [
        ("pending", "message"),
        ("sent", "message"),
        ("dead", "message"),
        ("skipped", "screen"),
    ] {
        sqlx::query(
            "INSERT INTO outbox (chat_id, kind, payload, status, next_attempt_at, created_at)
             VALUES (1, $1::outbox_kind, '{\"html\":\"OUTBOX-SECRET-CONTENT\"}'::jsonb,
                     $2::outbox_status, $3, $3)",
        )
        .bind(kind)
        .bind(status)
        .bind(now)
        .execute(&db.pool)
        .await
        .expect("outbox row");
    }

    for status in ["pending", "running", "done", "dead"] {
        sqlx::query(
            "INSERT INTO capture_jobs
                 (id, household_id, chat_id, payload, status, available_at, created_at)
             VALUES ($1, $2, 1, '{\"text\":\"CAPTURE-SECRET-CONTENT\"}'::jsonb,
                     $3::capture_job_status, $4, $4)",
        )
        .bind(Uuid::now_v7())
        .bind(household.household_id)
        .bind(status)
        .bind(now)
        .execute(&db.pool)
        .await
        .expect("capture job");
    }

    for (index, status) in ["pending", "sent", "cancelled"].into_iter().enumerate() {
        sqlx::query(
            "INSERT INTO notification_deliveries
                 (id, household_id, user_id, item_id, occurrence_key, kind, status,
                  scheduled_at, created_at, updated_at)
             VALUES ($1, $2, $3, NULL, $4, 'reminder'::notification_kind,
                     $5::notification_status, $6, $6, $6)",
        )
        .bind(Uuid::now_v7())
        .bind(household.household_id)
        .bind(household.owner_id)
        .bind(format!("occurrence-{index}"))
        .bind(status)
        .bind(now)
        .execute(&db.pool)
        .await
        .expect("notification delivery");
    }

    let output = run(&db.url, &["admin", "queue", "stats"]).await;
    assert!(output.status.success(), "{output:?}");
    let text = stdout(&output);

    let section = |name: &str| -> String {
        let start = text
            .lines()
            .position(|line| line == format!("{name}:"))
            .unwrap_or_else(|| panic!("missing section {name}:\n{text}"));
        text.lines()
            .skip(start + 1)
            .take_while(|line| line.starts_with("  "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let status_line = |name: &str, status: &str| -> i64 {
        section(name)
            .lines()
            .find_map(|line| line.strip_prefix(&format!("  {status}: ")))
            .unwrap_or_else(|| panic!("missing {name}.{status}:\n{text}"))
            .parse()
            .expect("status count")
    };

    assert_eq!(status_line("telegram_updates", "pending"), 2);
    assert_eq!(status_line("telegram_updates", "processed"), 1);
    assert_eq!(status_line("telegram_updates", "dead"), 1);
    assert_eq!(status_line("outbox", "pending"), 1);
    assert_eq!(status_line("outbox", "sent"), 1);
    assert_eq!(status_line("outbox", "dead"), 1);
    assert_eq!(status_line("outbox", "skipped"), 1);
    for status in ["pending", "running", "done", "dead"] {
        assert_eq!(status_line("capture_jobs", status), 1);
    }
    for status in ["pending", "sent", "cancelled"] {
        assert_eq!(status_line("notification_deliveries", status), 1);
    }

    let age = field(&text, "oldest_ready_age_seconds")
        .parse::<i64>()
        .expect("age in seconds");
    assert!(age >= 60, "the oldest ready update is about 90s old: {age}");

    for secret in [
        "PAYLOAD-SECRET-CONTENT",
        "OUTBOX-SECRET-CONTENT",
        "CAPTURE-SECRET-CONTENT",
        "message",
        "html",
    ] {
        assert!(
            !text.contains(secret),
            "queue stats must not print message content ({secret}):\n{text}"
        );
    }
}

fn webhook_env(url: &str, base_url: &str, token: &str) -> Command {
    let mut command = bin();
    command
        .env("DATABASE_URL", url)
        .env("ENV", "development")
        .env("PUBLIC_BASE_URL", "http://127.0.0.1:8080")
        .env("TELEGRAM_MODE", "polling")
        .env("TELEGRAM_BOT_TOKEN", token)
        .env("TELEGRAM_API_BASE_URL", base_url)
        .env("LLM_CAPTURE_ENABLED", "false")
        .env("RUST_LOG", "error");
    command
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_info_reports_state_without_the_bot_token() {
    const BOT_TOKEN: &str = "123456:SECRET-bot-token-webhook-info";
    const DB_PASSWORD: &str = "db-secret-password";

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{BOT_TOKEN}/getWebhookInfo")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "url": "https://user:password@example.test/webhooks/telegram?token=1",
                "pending_update_count": 7,
                "last_error_date": 1_700_000_000,
                "last_error_message": "connect https://user:password@example.test/hook failed",
                "max_connections": 40,
                "ip_address": "203.0.113.5"
            }
        })))
        .mount(&server)
        .await;

    let url = format!("postgres://tasklerq:{DB_PASSWORD}@127.0.0.1:5432/tasklerq");
    let output = webhook_env(&url, &server.uri(), BOT_TOKEN)
        .args(["admin", "webhook", "info"])
        .output()
        .await
        .expect("the CLI should run");
    assert!(output.status.success(), "{output:?}");

    let text = stdout(&output);
    assert!(
        text.contains("url: https://example.test/webhooks/telegram"),
        "{text}"
    );
    assert!(!text.contains("user:password"), "{text}");
    assert!(
        !text.contains("token=1"),
        "the webhook URL query must not be printed:\n{text}"
    );
    assert_eq!(field(&text, "pending_update_count"), "7");
    assert!(text.contains("last_error_date: 2023-11-14"), "{text}");
    assert_eq!(field(&text, "max_connections"), "40");
    assert_eq!(field(&text, "ip_address"), "203.0.113.5");

    for secret in [BOT_TOKEN, DB_PASSWORD, "user:password"] {
        assert!(!text.contains(secret), "stdout leaked {secret}:\n{text}");
        assert!(
            !stderr(&output).contains(secret),
            "stderr leaked {secret}:\n{}",
            stderr(&output)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_info_network_error_hides_the_bot_token_and_database_password() {
    const BOT_TOKEN: &str = "654321:SECRET-bot-token-network-error";
    const DB_PASSWORD: &str = "db-secret-password";

    let url = format!("postgres://tasklerq:{DB_PASSWORD}@127.0.0.1:5432/tasklerq");
    let output = webhook_env(&url, "http://127.0.0.1:1", BOT_TOKEN)
        .args(["admin", "webhook", "info"])
        .output()
        .await
        .expect("the CLI should run");

    assert!(!output.status.success(), "{output:?}");
    let combined = format!("{}{}", stdout(&output), stderr(&output));
    for secret in [BOT_TOKEN, DB_PASSWORD] {
        assert!(
            !combined.contains(secret),
            "webhook info leaked {secret}:\n{combined}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_info_reads_the_bot_token_from_the_console_settings() {
    const BOT_TOKEN: &str = "789012:SECRET-db-bot-token-webhook-info";

    let db = cli_database().await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{BOT_TOKEN}/getWebhookInfo")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "url": "https://hooks.example.test/webhooks/telegram",
                "pending_update_count": 3,
                "last_error_date": null,
                "last_error_message": null
            }
        })))
        .mount(&server)
        .await;

    let secret_key = BASE64.encode([9_u8; 32]);
    let key = SecretKey::parse(&secret_key).expect("32 bytes are a key");
    let cipher = SecretCipher::new(Some(key), None);
    let mut conn = db.pool.acquire().await.expect("connection");
    settings_api::write_value(&mut conn, "telegram.mode", serde_json::json!("polling"))
        .await
        .expect("mode");
    settings_api::write_secret(
        &mut conn,
        "telegram.bot_token",
        &SecretString::new(BOT_TOKEN),
        &cipher,
    )
    .await
    .expect("bot token");
    drop(conn);

    let output = bin()
        .env("DATABASE_URL", &db.url)
        .env("ENV", "development")
        .env("TASKLERQ_SECRET_KEY", &secret_key)
        .env("TELEGRAM_API_BASE_URL", server.uri())
        .env("RUST_LOG", "error")
        .args(["admin", "webhook", "info"])
        .output()
        .await
        .expect("the CLI should run");

    assert!(output.status.success(), "{output:?}");
    let text = stdout(&output);
    assert!(
        text.contains("url: https://hooks.example.test/webhooks/telegram"),
        "{text}"
    );
    assert_eq!(field(&text, "pending_update_count"), "3");
    assert!(
        !text.contains(BOT_TOKEN),
        "stdout leaked the bot token:\n{text}"
    );
    assert!(
        !stderr(&output).contains(BOT_TOKEN),
        "stderr leaked the bot token:\n{}",
        stderr(&output)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_info_reads_the_bot_token_of_an_incomplete_group() {
    const BOT_TOKEN: &str = "345678:SECRET-incomplete-group-webhook-info";

    let db = cli_database().await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/bot{BOT_TOKEN}/getWebhookInfo")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "url": "",
                "pending_update_count": 2,
                "last_error_date": null,
                "last_error_message": null
            }
        })))
        .mount(&server)
        .await;

    let secret_key = BASE64.encode([8_u8; 32]);
    let key = SecretKey::parse(&secret_key).expect("32 bytes are a key");
    let cipher = SecretCipher::new(Some(key), None);
    let mut conn = db.pool.acquire().await.expect("connection");
    // Группа неполная: режим webhook без секрета и адреса. Для диагностики
    // webhook токен всё равно нужен.
    settings_api::write_value(&mut conn, "telegram.mode", serde_json::json!("webhook"))
        .await
        .expect("mode");
    settings_api::write_secret(
        &mut conn,
        "telegram.bot_token",
        &SecretString::new(BOT_TOKEN),
        &cipher,
    )
    .await
    .expect("bot token");
    drop(conn);

    let output = bin()
        .env("DATABASE_URL", &db.url)
        .env("ENV", "development")
        .env("TASKLERQ_SECRET_KEY", &secret_key)
        .env("TELEGRAM_API_BASE_URL", server.uri())
        .env("RUST_LOG", "error")
        .args(["admin", "webhook", "info"])
        .output()
        .await
        .expect("the CLI should run");

    assert!(output.status.success(), "{output:?}");
    let text = stdout(&output);
    assert_eq!(field(&text, "pending_update_count"), "2");
    assert!(
        text.contains("url: "),
        "the empty webhook url is still reported:\n{text}"
    );
    assert!(
        !text.contains(BOT_TOKEN),
        "stdout leaked the bot token:\n{text}"
    );
    assert!(
        !stderr(&output).contains(BOT_TOKEN),
        "stderr leaked the bot token:\n{}",
        stderr(&output)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_contains_own_data_only_and_no_secrets() {
    use tasklerq::domain::models::{ListKind, RecurrenceFreq};
    use tasklerq::storage::repositories::{items, lists};

    let db = cli_database().await;
    let ours = support::create_household(&db.pool).await;
    let other = support::create_household(&db.pool).await;

    let mut item = support::new_item(ours.tasks_list_id, "Купить молоко");
    item.tags = vec!["молоко".to_owned()];
    item.subtasks = vec![support::subtask("Взять сумку")];
    let item = support::create_item(&db.pool, &ours, ours.tasks_list_id, &ours.owner(), item).await;
    assert_eq!(item.tags.len(), 1);

    // Архивный список остаётся в выгрузке.
    let now = Utc::now();
    let mut conn = db.pool.acquire().await.expect("connection");
    let archived_list = lists::create(
        &mut conn,
        ours.household_id,
        ListKind::Checklist,
        "Архивный список",
        now,
    )
    .await
    .expect("list");
    lists::update(
        &mut conn,
        ours.household_id,
        archived_list.id,
        None,
        Some(true),
        true,
        now,
    )
    .await
    .expect("archive");

    // Выполненная задача.
    let completed = support::create_item(
        &db.pool,
        &ours,
        ours.tasks_list_id,
        &ours.owner(),
        support::new_item(ours.tasks_list_id, "Выполненная задача"),
    )
    .await;
    items::complete(
        &mut conn,
        ours.household_id,
        &ours.owner(),
        completed.id,
        None,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete");

    // Задача с назначением и повторением.
    let mut recurring = support::new_item(ours.tasks_list_id, "Полить цветы");
    recurring.assignee_user_id = Some(ours.member_id);
    recurring.recurrence = Some(support::recurrence(RecurrenceFreq::Daily, Vec::new()));
    let recurring = support::create_item(
        &db.pool,
        &ours,
        ours.tasks_list_id,
        &ours.owner(),
        recurring,
    )
    .await;

    let foreign = support::create_item(
        &db.pool,
        &other,
        other.tasks_list_id,
        &other.owner(),
        support::new_item(other.tasks_list_id, "ЧУЖАЯ ЗАДАЧА"),
    )
    .await;

    let deleted = support::create_item(
        &db.pool,
        &ours,
        ours.tasks_list_id,
        &ours.owner(),
        support::new_item(ours.tasks_list_id, "УДАЛЁННАЯ ЗАДАЧА"),
    )
    .await;
    sqlx::query("UPDATE items SET deleted_at = now() WHERE id = $1")
        .bind(deleted.id)
        .execute(&mut *conn)
        .await
        .expect("soft delete");

    // Напоминание по задаче попадает в блок `reminders`.
    sqlx::query(
        "INSERT INTO notification_deliveries
             (id, household_id, user_id, item_id, occurrence_key, kind, status,
              scheduled_at, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 'export-occurrence', 'reminder'::notification_kind,
                 'pending'::notification_status, $5, $5, $5)",
    )
    .bind(Uuid::now_v7())
    .bind(ours.household_id)
    .bind(ours.owner_id)
    .bind(recurring.id)
    .bind(now)
    .execute(&mut *conn)
    .await
    .expect("delivery");
    drop(conn);

    // Токены, callback-токены и llm_runs не должны попасть в выгрузку.
    let token = support::issue_token(&db.pool, ours.household_id, &["ha:read"]).await;
    let token_hash = hash_token(&token);
    sqlx::query(
        "INSERT INTO callback_tokens
             (token_hash, telegram_user_id, household_id, action, payload, expires_at)
         VALUES ('CALLBACK-SECRET-HASH', 1, $1, 'done', '{\"secret\":\"CALLBACK-PAYLOAD\"}', now())",
    )
    .bind(ours.household_id)
    .execute(&db.pool)
    .await
    .expect("callback token");
    sqlx::query(
        "INSERT INTO llm_runs
             (id, household_id, user_id, source, mode, status, latency_ms, created_at)
         VALUES ($1, $2, $3, 'telegram', 'auto', 'success', 1, now())",
    )
    .bind(Uuid::now_v7())
    .bind(ours.household_id)
    .bind(ours.owner_id)
    .execute(&db.pool)
    .await
    .expect("llm run");

    let household_id = ours.household_id.to_string();
    let output = run(&db.url, &["admin", "export", "--household", &household_id]).await;
    assert!(output.status.success(), "{output:?}");
    let text = stdout(&output);
    let export: Value = serde_json::from_str(&text).expect("stdout is JSON");
    assert_eq!(export["household"]["id"], household_id);
    assert_eq!(export["household"]["timezone"], "Europe/Moscow");

    let items = export["items"].as_array().expect("items array");
    let exported = items
        .iter()
        .find(|item| item["title"] == "Купить молоко")
        .expect("the created item is exported");
    assert_eq!(exported["title"], "Купить молоко");
    assert_eq!(exported["tags"][0]["name"], "молоко");
    assert_eq!(exported["subtasks"][0]["title"], "Взять сумку");

    // Архивный список остаётся в выгрузке.
    let lists = export["lists"].as_array().expect("lists array");
    let archived = lists
        .iter()
        .find(|list| list["name"] == "Архивный список")
        .expect("the archived list is exported");
    assert_eq!(archived["is_archived"], true);

    // Выполненная задача с назначением, повторением и напоминанием.
    let completed_export = items
        .iter()
        .find(|item| item["title"] == "Выполненная задача")
        .expect("the completed item is exported");
    assert_eq!(completed_export["status"], "done");

    let recurring_export = items
        .iter()
        .find(|item| item["title"] == "Полить цветы")
        .expect("the recurring item is exported");
    assert_eq!(
        recurring_export["assignee_user_id"],
        ours.member_id.to_string()
    );
    assert!(
        recurring_export["recurrence"].is_object(),
        "the recurrence rule is exported: {recurring_export}"
    );
    let reminders = recurring_export["reminders"]
        .as_array()
        .expect("reminders array");
    let reminder = reminders
        .iter()
        .find(|reminder| reminder["occurrence_key"] == "export-occurrence")
        .expect("the reminder attached to the item is exported");
    assert_eq!(reminder["kind"], "reminder");
    assert_eq!(reminder["status"], "pending");

    assert!(
        items.iter().all(|item| item["title"] != "ЧУЖАЯ ЗАДАЧА"),
        "another household must not be exported:\n{text}"
    );
    assert!(
        items.iter().all(|item| item["title"] != "УДАЛЁННАЯ ЗАДАЧА"),
        "soft-deleted items are excluded:\n{text}"
    );

    let members = export["members"].as_array().expect("members array");
    assert_eq!(members.len(), 2);
    for member in members {
        assert!(member.get("display_name").is_some());
        assert!(member.get("username").is_some());
        assert!(member.get("role").is_some());
        assert!(
            member.get("telegram_user_id").is_none(),
            "Telegram ids are not part of the export"
        );
        assert!(member.get("settings").is_some());
    }

    for forbidden in [
        token.as_str(),
        token_hash.as_str(),
        "token_hash",
        "CALLBACK-SECRET-HASH",
        "CALLBACK-PAYLOAD",
        "llm_runs",
        "outbox",
        "foreign-id",
    ] {
        assert!(
            !text.contains(forbidden),
            "export leaked {forbidden}:\n{text}"
        );
    }
    assert!(!text.contains(&foreign.id.to_string()));

    // Файл выгрузки создаётся с правами 0600, в том числе поверх файла с
    // чужими правами.
    let dir = std::env::temp_dir().join(format!("tasklerq-export-{}", Uuid::now_v7().simple()));
    std::fs::create_dir_all(&dir).expect("temporary directory");
    let path = dir.join("export.json");
    std::fs::write(&path, "прежнее содержимое").expect("pre-existing export file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("pre-existing permissions");
    }
    let to_file = run(
        &db.url,
        &[
            "admin",
            "export",
            "--household",
            &household_id,
            "--output",
            path.to_str().expect("path"),
        ],
    )
    .await;
    assert!(to_file.status.success(), "{to_file:?}");
    assert!(stdout(&to_file).is_empty(), "the file export is quiet");
    let written = std::fs::read_to_string(&path).expect("export file");
    assert!(written.contains("Купить молоко"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "export file permissions");
    }

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_uses_the_only_household_when_not_specified() {
    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;

    let output = run(&db.url, &["admin", "export"]).await;
    assert!(output.status.success(), "{output:?}");
    let export: Value = serde_json::from_str(&stdout(&output)).expect("stdout is JSON");
    assert_eq!(
        export["household"]["id"],
        household.household_id.to_string(),
        "the single household is used without --household"
    );
}

/// `admin export` пишет одно событие `household_exported` без содержимого.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_records_one_household_exported_audit_event_without_content() {
    const TASK_TITLE: &str = "СЕКРЕТНАЯ ЗАДАЧА ЭКСПОРТА CLI";

    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;
    support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        support::new_item(household.tasks_list_id, TASK_TITLE),
    )
    .await;

    let household_id = household.household_id.to_string();
    let output = run(&db.url, &["admin", "export", "--household", &household_id]).await;
    assert!(output.status.success(), "{output:?}");

    let events: Vec<(String, Option<Uuid>, Value)> = sqlx::query_as(
        "SELECT actor_type::text, household_id, payload
         FROM audit_events
         WHERE event_type::text = 'household_exported'
         ORDER BY created_at, id",
    )
    .fetch_all(&db.pool)
    .await
    .expect("the export audit events");
    assert_eq!(events.len(), 1, "one export event: {events:?}");
    assert_eq!(events[0].0, "system", "the system actor writes the event");
    assert_eq!(
        events[0].1,
        Some(household.household_id),
        "the event names the exported household"
    );
    assert_eq!(
        events[0].2,
        serde_json::json!({}),
        "the export event has an empty payload"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_token_create_requires_household_even_when_unique() {
    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;

    let without = run_with_tenancy(
        &db.url,
        "multi",
        &[
            "admin", "token", "create", "--name", "HA", "--scopes", "ha:read",
        ],
    )
    .await;
    assert!(!without.status.success(), "{without:?}");
    let combined = format!("{}{}", stdout(&without), stderr(&without));
    assert!(
        combined.contains("--household"),
        "multi must ask for --household:\n{combined}"
    );
    let tokens: i64 = sqlx::query_scalar("SELECT count(*) FROM api_tokens WHERE household_id = $1")
        .bind(household.household_id)
        .fetch_one(&db.pool)
        .await
        .expect("token count");
    assert_eq!(tokens, 0, "no token is created without --household");

    let household_id = household.household_id.to_string();
    let with = run_with_tenancy(
        &db.url,
        "multi",
        &[
            "admin",
            "token",
            "create",
            "--household",
            &household_id,
            "--name",
            "HA",
            "--scopes",
            "ha:read",
        ],
    )
    .await;
    assert!(with.status.success(), "{with:?}");
    let token = field(&stdout(&with), "token");
    assert!(token.starts_with("tlq_"), "the token is printed once");
    let tokens: i64 = sqlx::query_scalar("SELECT count(*) FROM api_tokens WHERE household_id = $1")
        .bind(household.household_id)
        .fetch_one(&db.pool)
        .await
        .expect("token count");
    assert_eq!(tokens, 1, "the explicit household gets the token");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_export_requires_household_even_when_unique() {
    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;
    let dir = std::env::temp_dir().join(format!("tasklerq-export-{}", Uuid::now_v7().simple()));
    std::fs::create_dir_all(&dir).expect("temporary directory");
    let path = dir.join("export.json");
    let path_str = path.to_str().expect("path");

    let without =
        run_with_tenancy(&db.url, "multi", &["admin", "export", "--output", path_str]).await;
    assert!(!without.status.success(), "{without:?}");
    let combined = format!("{}{}", stdout(&without), stderr(&without));
    assert!(
        combined.contains("--household"),
        "multi must ask for --household:\n{combined}"
    );
    assert!(stdout(&without).is_empty(), "no JSON is written to stdout");
    assert!(!path.exists(), "no export file is created");

    let household_id = household.household_id.to_string();
    let with = run_with_tenancy(
        &db.url,
        "multi",
        &[
            "admin",
            "export",
            "--household",
            &household_id,
            "--output",
            path_str,
        ],
    )
    .await;
    assert!(with.status.success(), "{with:?}");
    let written = std::fs::read_to_string(&path).expect("export file");
    let export: Value = serde_json::from_str(&written).expect("file is JSON");
    assert_eq!(export["household"]["id"], household_id);

    std::fs::remove_dir_all(&dir).ok();
}

/// Ключ шифрования, все 32 байта которого равны `byte`, в base64.
fn encoded_key(byte: u8) -> String {
    BASE64.encode([byte; 32])
}

fn secret_key(byte: u8) -> SecretKey {
    SecretKey::parse(&encoded_key(byte)).expect("32 bytes are a key")
}

fn key_cipher(byte: u8) -> SecretCipher {
    SecretCipher::new(Some(secret_key(byte)), None)
}

async fn store_secret(
    pool: &PgPool,
    household: Option<Uuid>,
    key: &str,
    plaintext: &str,
    cipher: &SecretCipher,
) {
    let context = match household {
        Some(household_id) => SecretContext::household(household_id, key),
        None => SecretContext::installation(key),
    };
    let blob = cipher
        .encrypt(&context, &SecretString::new(plaintext))
        .expect("encryption with the test key succeeds");
    let scope = if household.is_some() {
        "household"
    } else {
        "installation"
    };
    let mut conn = pool.acquire().await.expect("connection");
    settings_repository::set_secret(&mut conn, scope, household, key, &blob)
        .await
        .expect("the secret row is written");
}

async fn stored_row(
    pool: &PgPool,
    household: Option<Uuid>,
    key: &str,
) -> (Vec<u8>, chrono::DateTime<Utc>) {
    sqlx::query_as(
        "SELECT secret, updated_at
         FROM settings
         WHERE scope = $1 AND household_id IS NOT DISTINCT FROM $2 AND key = $3",
    )
    .bind(if household.is_some() {
        "household"
    } else {
        "installation"
    })
    .bind(household)
    .bind(key)
    .fetch_one(pool)
    .await
    .expect("the secret row exists")
}

async fn run_rotate(url: &str, current: Option<u8>, old: Option<u8>) -> Output {
    let mut command = bin();
    command
        .env("DATABASE_URL", url)
        .env("RUST_LOG", "error")
        .env_remove("TASKLERQ_SECRET_KEY")
        .env_remove("TASKLERQ_SECRET_KEY_OLD")
        .args(["admin", "secret-key", "rotate"])
        .stdin(Stdio::null());
    if let Some(byte) = current {
        command.env("TASKLERQ_SECRET_KEY", encoded_key(byte));
    }
    if let Some(byte) = old {
        command.env("TASKLERQ_SECRET_KEY_OLD", encoded_key(byte));
    }
    command.output().await.expect("the CLI should run")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_key_rotate_reencrypts_secrets_with_the_new_key() {
    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;
    let household_id = household.household_id;
    store_secret(
        &db.pool,
        None,
        "llm.primary.token",
        "SECRET-primary-token",
        &key_cipher(1),
    )
    .await;
    store_secret(
        &db.pool,
        None,
        "llm.fallback.token",
        "SECRET-fallback-token",
        &key_cipher(1),
    )
    .await;
    // Строка household и неизвестный этой версии ключ: контекст шифротекста
    // строится из полей строки, а не из перечня ключей.
    store_secret(
        &db.pool,
        Some(household_id),
        "llm.primary.token",
        "SECRET-household-token",
        &key_cipher(1),
    )
    .await;
    store_secret(
        &db.pool,
        None,
        "llm.zzz.unknown",
        "SECRET-unknown-token",
        &key_cipher(1),
    )
    .await;

    let output = run_rotate(&db.url, Some(2), Some(1)).await;

    assert!(output.status.success(), "{output:?}");
    let text = stdout(&output);
    assert!(text.contains("4 перешифровано"), "{text}");
    assert!(
        !text.contains("SECRET-"),
        "values must not be printed:\n{text}"
    );

    let cases = [
        (
            None,
            "llm.primary.token",
            SecretContext::installation("llm.primary.token"),
            "SECRET-primary-token",
        ),
        (
            None,
            "llm.fallback.token",
            SecretContext::installation("llm.fallback.token"),
            "SECRET-fallback-token",
        ),
        (
            Some(household_id),
            "llm.primary.token",
            SecretContext::household(household_id, "llm.primary.token"),
            "SECRET-household-token",
        ),
        (
            None,
            "llm.zzz.unknown",
            SecretContext::installation("llm.zzz.unknown"),
            "SECRET-unknown-token",
        ),
    ];

    for (household, key, context, plaintext) in cases {
        let (blob, _) = stored_row(&db.pool, household, key).await;
        assert_eq!(
            key_id(&blob),
            Some(KeyId::of(&secret_key(2))),
            "{key} must be under the new key"
        );
        assert_eq!(
            key_cipher(2)
                .decrypt(&context, &blob)
                .expect("the new key reads the secret with the row context")
                .expose(),
            plaintext
        );
        assert_eq!(
            key_cipher(1).decrypt(&context, &blob),
            Err(SecretError::Undecryptable),
            "{key} must not be readable by the old key alone"
        );
    }

    let (household_blob, _) = stored_row(&db.pool, Some(household_id), "llm.primary.token").await;
    assert_eq!(
        key_cipher(2).decrypt(
            &SecretContext::installation("llm.primary.token"),
            &household_blob
        ),
        Err(SecretError::Undecryptable),
        "a household row must not decrypt with the installation context"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_key_rotate_rejects_a_tampered_secret_under_the_current_key() {
    let db = cli_database().await;
    store_secret(
        &db.pool,
        None,
        "llm.primary.token",
        "SECRET-primary-token",
        &key_cipher(2),
    )
    .await;

    sqlx::query(
        "UPDATE settings
            SET secret = set_byte(secret, octet_length(secret) - 1,
                                  get_byte(secret, octet_length(secret) - 1) # 1)
          WHERE scope = 'installation' AND household_id IS NULL
            AND key = 'llm.primary.token'",
    )
    .execute(&db.pool)
    .await
    .expect("the secret is tampered with");
    let before = stored_row(&db.pool, None, "llm.primary.token").await;

    let output = run_rotate(&db.url, Some(2), Some(1)).await;

    assert!(!output.status.success(), "{output:?}");
    let combined = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        combined.contains("llm.primary.token"),
        "the CLI must name the setting it cannot decrypt:\n{combined}"
    );
    assert!(
        !combined.contains("SECRET-"),
        "secret values must not be printed:\n{combined}"
    );

    let after = stored_row(&db.pool, None, "llm.primary.token").await;
    assert_eq!(after.0, before.0, "a tampered row must stay unchanged");
    assert_eq!(
        after.1, before.1,
        "a failed rotation must not change updated_at"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_key_rotate_does_not_touch_rows_under_the_current_key() {
    let db = cli_database().await;
    store_secret(
        &db.pool,
        None,
        "llm.primary.token",
        "SECRET-primary-token",
        &key_cipher(1),
    )
    .await;

    let first = run_rotate(&db.url, Some(2), Some(1)).await;
    assert!(first.status.success(), "{first:?}");
    let before = stored_row(&db.pool, None, "llm.primary.token").await;

    let second = run_rotate(&db.url, Some(2), Some(1)).await;

    assert!(second.status.success(), "{second:?}");
    let text = stdout(&second);
    assert!(text.contains("0 перешифровано"), "{text}");
    assert!(text.contains("1 уже"), "{text}");
    let after = stored_row(&db.pool, None, "llm.primary.token").await;
    assert_eq!(after.0, before.0, "the ciphertext must stay unchanged");
    assert_eq!(after.1, before.1, "a second run must not change updated_at");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_key_rotate_rolls_back_and_names_the_setting_it_cannot_decrypt() {
    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;
    let household_id = household.household_id;
    store_secret(
        &db.pool,
        Some(household_id),
        "llm.primary.token",
        "SECRET-household-token",
        &key_cipher(1),
    )
    .await;
    store_secret(
        &db.pool,
        Some(household_id),
        "llm.zzz.broken",
        "SECRET-broken-token",
        &key_cipher(3),
    )
    .await;
    store_secret(
        &db.pool,
        None,
        "llm.fallback.token",
        "SECRET-installation-token",
        &key_cipher(1),
    )
    .await;

    let rows = [
        (
            Some(household_id),
            "llm.primary.token",
            stored_row(&db.pool, Some(household_id), "llm.primary.token").await,
        ),
        (
            Some(household_id),
            "llm.zzz.broken",
            stored_row(&db.pool, Some(household_id), "llm.zzz.broken").await,
        ),
        (
            None,
            "llm.fallback.token",
            stored_row(&db.pool, None, "llm.fallback.token").await,
        ),
    ];

    let output = run_rotate(&db.url, Some(2), Some(1)).await;

    assert!(!output.status.success(), "{output:?}");
    let combined = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        combined.contains("llm.zzz.broken"),
        "the CLI must name the undecryptable setting:\n{combined}"
    );
    assert!(
        combined.contains(&household_id.to_string()),
        "the CLI must name the household of the setting:\n{combined}"
    );
    assert!(
        !combined.contains("SECRET-"),
        "secret values must not be printed:\n{combined}"
    );

    for (household, key, before) in rows {
        let after = stored_row(&db.pool, household, key).await;
        assert_eq!(
            after.0, before.0,
            "{key} must stay byte-identical after rollback"
        );
        assert_eq!(
            after.1, before.1,
            "{key} must keep updated_at after rollback"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_key_rotate_without_the_current_key_explains_what_to_set() {
    let db = cli_database().await;

    let output = run_rotate(&db.url, None, Some(1)).await;

    assert!(!output.status.success(), "{output:?}");
    let combined = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        combined.contains("TASKLERQ_SECRET_KEY"),
        "the error must name the missing parameter:\n{combined}"
    );
    assert!(
        combined.contains("openssl rand -base64 32"),
        "the error must hint at the key format:\n{combined}"
    );
    assert!(
        !combined.contains(&encoded_key(1)),
        "key values must not be printed:\n{combined}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_key_rotate_rejects_an_invalid_key_without_printing_it() {
    let db = cli_database().await;
    let invalid = "not-base64-SECRET-key";

    let output = bin()
        .env("DATABASE_URL", &db.url)
        .env("RUST_LOG", "error")
        .env("TASKLERQ_SECRET_KEY", invalid)
        .env_remove("TASKLERQ_SECRET_KEY_OLD")
        .args(["admin", "secret-key", "rotate"])
        .stdin(Stdio::null())
        .output()
        .await
        .expect("the CLI should run");

    assert!(!output.status.success(), "{output:?}");
    let combined = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        combined.contains("TASKLERQ_SECRET_KEY"),
        "the error must name the invalid parameter:\n{combined}"
    );
    assert!(
        !combined.contains(invalid),
        "the invalid key value must not be printed:\n{combined}"
    );
}

/// `admin setup-code` печатает код один раз, а новый выпуск гасит прежний.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_code_prints_a_usable_code_and_revokes_the_previous_one() {
    let db = cli_database().await;

    let first = run(&db.url, &["admin", "setup-code"]).await;
    assert!(first.status.success(), "{first:?}");
    let first_text = stdout(&first);
    let first_code = first_text
        .lines()
        .next()
        .expect("the code line")
        .trim()
        .to_owned();
    assert!(
        first_code.len() >= 22,
        "the setup code must carry at least 128 bits: {first_text}"
    );
    assert!(
        stderr(&first).contains("/admin/setup"),
        "the command must point to the setup page:\n{}",
        stderr(&first)
    );

    let second = run(&db.url, &["admin", "setup-code"]).await;
    assert!(second.status.success(), "{second:?}");
    let second_text = stdout(&second);
    let second_code = second_text
        .lines()
        .next()
        .expect("the code line")
        .trim()
        .to_owned();
    assert_ne!(first_code, second_code, "every issue makes a new code");

    let combined = format!("{}{}", stdout(&second), stderr(&second));
    assert_eq!(
        combined.matches(&second_code).count(),
        1,
        "the code must be printed once and not logged again:\n{combined}"
    );

    let mut conn = db.pool.acquire().await.expect("connection");
    let previous = codes::use_code(&mut conn, Purpose::Setup, &first_code, Utc::now()).await;
    assert!(
        previous.is_err(),
        "the previous setup code must be revoked by the new issue"
    );
    codes::use_code(&mut conn, Purpose::Setup, &second_code, Utc::now())
        .await
        .expect("the printed code must work as a setup code");
}

/// `admin setup-code` при существующей учётке завершается ошибкой и новой
/// строки не создаёт.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_code_with_an_account_suggests_reset_password() {
    let db = cli_database().await;
    sqlx::query(
        "INSERT INTO admin_accounts (id, username, password_hash)
         VALUES ($1, 'admin', '$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA')",
    )
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await
    .expect("administrator account");

    let output = run(&db.url, &["admin", "setup-code"]).await;
    assert!(
        !output.status.success(),
        "setup-code must fail when the account exists: {output:?}"
    );
    let combined = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        combined.contains("reset-password"),
        "the error must suggest reset-password:\n{combined}"
    );

    let codes: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_one_time_codes")
        .fetch_one(&db.pool)
        .await
        .expect("code count");
    assert_eq!(codes, 0, "no code is issued for an existing account");
}

/// Запуск CLI с явным `ADMIN_BIND_ADDR`; без значения переменная убрана.
async fn run_with_admin_addr(url: &str, admin_bind_addr: Option<&str>, args: &[&str]) -> Output {
    run_with_admin_addr_and_log(url, admin_bind_addr, "error", args).await
}

/// То же с явным `RUST_LOG`: проверки контракта stdout не должны прятать
/// предупреждения фильтром `error`.
async fn run_with_admin_addr_and_log(
    url: &str,
    admin_bind_addr: Option<&str>,
    rust_log: &str,
    args: &[&str],
) -> Output {
    let mut command = bin();
    command
        .env("DATABASE_URL", url)
        .env("RUST_LOG", rust_log)
        .env_remove("ADMIN_BIND_ADDR")
        .args(args)
        .stdin(Stdio::null());
    if let Some(value) = admin_bind_addr {
        command.env("ADMIN_BIND_ADDR", value);
    }
    command.output().await.expect("the CLI should run")
}

async fn insert_admin_account(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO admin_accounts (id, username, password_hash)
         VALUES ($1, 'admin', '$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA')",
    )
    .bind(Uuid::now_v7())
    .execute(pool)
    .await
    .expect("administrator account");
}

/// `admin reset-password` печатает путь, срок и порт, пишет аудит без кода и
/// гасит прежнюю ссылку.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_password_prints_a_recovery_path_and_revokes_the_previous_link() {
    let db = cli_database().await;
    insert_admin_account(&db.pool).await;

    let first = run_with_admin_addr(
        &db.url,
        Some("127.0.0.1:19181"),
        &["admin", "reset-password"],
    )
    .await;
    assert!(first.status.success(), "{first:?}");
    let text = stdout(&first);
    let path = text.lines().next().expect("the link line").trim();
    let code = path
        .strip_prefix("/admin/recover/")
        .unwrap_or_else(|| panic!("the first line must be the recovery path:\n{text}"))
        .to_owned();
    assert!(code.len() >= 22, "at least 128 bits: {text}");
    assert!(
        text.contains("15"),
        "the output must name the 15 minute lifetime:\n{text}"
    );
    let hint = stderr(&first);
    assert!(
        hint.contains(":19181"),
        "the hint must use the port from ADMIN_BIND_ADDR:\n{hint}"
    );
    assert!(
        hint.contains("/admin/recover/"),
        "the hint must point to the recovery page:\n{hint}"
    );
    assert!(
        !hint.contains("<порт>"),
        "the literal placeholder must be replaced:\n{hint}"
    );

    let payloads: Vec<(String, Option<Uuid>, Value)> = sqlx::query_as(
        "SELECT actor_type::text, household_id, payload FROM audit_events
         WHERE event_type::text = 'admin_recovery_issued'
         ORDER BY created_at, id",
    )
    .fetch_all(&db.pool)
    .await
    .expect("admin_recovery_issued events");
    assert_eq!(payloads.len(), 1, "one issued link leaves one event");
    assert_eq!(payloads[0].0, "system");
    assert_eq!(payloads[0].1, None);
    assert!(
        !payloads[0].2.to_string().contains(&code),
        "the code must not be written to the audit: {:?}",
        payloads[0].2
    );

    let second = run_with_admin_addr(
        &db.url,
        Some("127.0.0.1:19181"),
        &["admin", "reset-password"],
    )
    .await;
    assert!(second.status.success(), "{second:?}");
    let second_text = stdout(&second);
    let second_path = second_text.lines().next().expect("the link line").trim();
    let second_code = second_path
        .strip_prefix("/admin/recover/")
        .expect("the recovery path")
        .to_owned();
    assert_ne!(code, second_code, "every issue makes a new link");

    let mut conn = db.pool.acquire().await.expect("connection");
    let previous = codes::use_code(&mut conn, Purpose::Recovery, &code, Utc::now()).await;
    assert!(
        previous.is_err(),
        "the previous recovery link must be revoked by the new issue"
    );
    codes::use_code(&mut conn, Purpose::Recovery, &second_code, Utc::now())
        .await
        .expect("the printed link must work as a recovery code");
}

/// Без учётной записи ссылку выпускать некуда: подсказка ведёт к setup-коду.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_password_without_an_account_suggests_setup_code() {
    let db = cli_database().await;

    let output = run(&db.url, &["admin", "reset-password"]).await;
    assert!(!output.status.success(), "{output:?}");
    let combined = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        combined.contains("setup-code"),
        "the error must suggest the setup command:\n{combined}"
    );

    let codes: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_one_time_codes")
        .fetch_one(&db.pool)
        .await
        .expect("code count");
    assert_eq!(codes, 0, "no code is issued without an account");
}

/// `setup-code` называет порт из `ADMIN_BIND_ADDR` вместо заглушки.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_code_prints_the_admin_port_from_the_environment() {
    let db = cli_database().await;

    let output =
        run_with_admin_addr(&db.url, Some("127.0.0.1:19182"), &["admin", "setup-code"]).await;
    assert!(output.status.success(), "{output:?}");
    let hint = stderr(&output);
    assert!(
        hint.contains(":19182"),
        "the hint must name the console port:\n{hint}"
    );
    assert!(
        !hint.contains("<порт>"),
        "the literal placeholder must be replaced:\n{hint}"
    );
}

/// `ADMIN_BIND_ADDR=disabled` — код выпускается, но CLI предупреждает, что
/// консоль выключена.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_code_warns_when_the_console_is_disabled() {
    let db = cli_database().await;

    let output = run_with_admin_addr(&db.url, Some("disabled"), &["admin", "setup-code"]).await;
    assert!(output.status.success(), "{output:?}");
    let hint = stderr(&output);
    assert!(
        hint.contains("disabled") && hint.contains("выключена"),
        "the CLI must warn that the console is disabled:\n{hint}"
    );
}

/// Невалидный `ADMIN_BIND_ADDR` не роняет выпуск кода и ссылки: подсказка
/// остаётся без порта и не выдаёт себя за `disabled`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_admin_bind_addr_does_not_fail_the_cli() {
    let db = cli_database().await;

    // `info`, а не `error`: предупреждение журнала не должно прятаться за
    // фильтром и обязано не попадать в stdout перед кодом.
    let setup = run_with_admin_addr_and_log(
        &db.url,
        Some("localhost:abc"),
        "info",
        &["admin", "setup-code"],
    )
    .await;
    assert!(setup.status.success(), "{setup:?}");
    let code_text = stdout(&setup);
    let mut code_lines = code_text.lines();
    let code = code_lines.next().expect("the setup code line");
    assert!(code.len() >= 22, "the setup code is printed:\n{code_text}");
    assert!(
        code_lines.next().is_none(),
        "stdout must contain only the setup code:\n{code_text}"
    );
    let hint = stderr(&setup);
    assert!(
        hint.contains("ADMIN_BIND_ADDR не разобран"),
        "the hint must name the invalid parameter:\n{hint}"
    );
    assert!(
        hint.contains("/admin/setup"),
        "the hint must still point to the setup page:\n{hint}"
    );
    assert!(
        !hint.contains("выключена"),
        "an invalid value must not look like `disabled`:\n{hint}"
    );

    insert_admin_account(&db.pool).await;
    let reset = run_with_admin_addr_and_log(
        &db.url,
        Some("not-an-address"),
        "info",
        &["admin", "reset-password"],
    )
    .await;
    assert!(reset.status.success(), "{reset:?}");
    let reset_text = stdout(&reset);
    let mut reset_lines = reset_text.lines();
    let path = reset_lines.next().expect("the recovery path line");
    assert!(
        path.starts_with("/admin/recover/"),
        "the recovery path is printed:\n{reset_text}"
    );
    assert!(
        reset_lines
            .next()
            .is_some_and(|line| line.starts_with("Срок действия: ")),
        "the lifetime follows the path:\n{reset_text}"
    );
    assert!(
        reset_lines.next().is_none(),
        "stdout must contain only the path and lifetime:\n{reset_text}"
    );
    let hint = stderr(&reset);
    assert!(
        hint.contains("ADMIN_BIND_ADDR не разобран") && hint.contains("/admin/recover/"),
        "the hint must point to the recovery page without a port:\n{hint}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_includes_shopping_categories_stores_memory_and_isolates_households() {
    use tasklerq::config::TenancyMode;
    use tasklerq::domain::models::Field;
    use tasklerq::storage::repositories::shopping;

    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;
    let foreign = support::create_household(&db.pool).await;
    let now = Utc::now();

    let mut conn = db.pool.acquire().await.expect("connection");
    let cats = shopping::list_categories(&mut conn, household.household_id)
        .await
        .expect("categories");
    assert_eq!(cats.len(), 11);
    let custom_cat = shopping::create_category(&mut conn, household.household_id, "Зоотовары", now)
        .await
        .expect("create custom category");
    let store = shopping::create_store(&mut conn, household.household_id, "Пятёрочка", now)
        .await
        .expect("create store");
    let store_order = vec![custom_cat.id, cats[0].id];
    shopping::set_store_order(
        &mut conn,
        household.household_id,
        store.id,
        &store_order,
        now,
    )
    .await
    .expect("set store order");

    // Позиция с категорией также обучает память.
    let mut food = support::new_item(household.shopping_list_id, "Корм для кота");
    food.category_id = Field::Value(custom_cat.id);
    let food = support::create_item(
        &db.pool,
        &household,
        household.shopping_list_id,
        &household.owner(),
        food,
    )
    .await;
    shopping::remember_category(
        &mut conn,
        household.household_id,
        "Авокадо",
        cats[0].id,
        now,
    )
    .await
    .expect("remember avocado");

    // Данные чужого household не должны попасть в выгрузку.
    let foreign_cat =
        shopping::create_category(&mut conn, foreign.household_id, "ЧУЖОЙ ОТДЕЛ", now)
            .await
            .expect("foreign category");
    let foreign_store =
        shopping::create_store(&mut conn, foreign.household_id, "ЧУЖОЙ МАГАЗИН", now)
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
    shopping::remember_category(
        &mut conn,
        foreign.household_id,
        "чужой товар памяти",
        foreign_cat.id,
        now,
    )
    .await
    .expect("foreign memory");

    let exported = tasklerq::admin::export(
        &db.pool,
        TenancyMode::Multi,
        Some(household.household_id),
        now,
    )
    .await
    .expect("export");
    let json = serde_json::to_value(&exported).expect("serialize export");
    let text = json.to_string();

    let exported_cats = json["shopping_categories"]
        .as_array()
        .expect("shopping_categories array");
    assert_eq!(exported_cats.len(), 12);
    let found_cat = exported_cats
        .iter()
        .find(|c| c["id"] == custom_cat.id.to_string())
        .expect("custom category exported");
    assert_eq!(found_cat["name"], "Зоотовары");
    assert_eq!(found_cat["position"], 11);
    assert!(found_cat.get("created_at").is_some());
    assert!(found_cat.get("updated_at").is_some());

    let exported_stores = json["shopping_stores"]
        .as_array()
        .expect("shopping_stores array");
    assert_eq!(exported_stores.len(), 1);
    assert_eq!(exported_stores[0]["id"], store.id.to_string());
    assert_eq!(exported_stores[0]["name"], "Пятёрочка");
    assert_eq!(
        exported_stores[0]["category_ids"],
        serde_json::json!([custom_cat.id, cats[0].id])
    );
    assert!(exported_stores[0].get("created_at").is_some());
    assert!(exported_stores[0].get("updated_at").is_some());

    let exported_memory = json["shopping_category_memory"]
        .as_array()
        .expect("shopping_category_memory array");
    assert_eq!(exported_memory.len(), 2);
    assert_eq!(exported_memory[0]["normalized_title"], "авокадо");
    assert_eq!(exported_memory[0]["category_id"], cats[0].id.to_string());
    assert!(exported_memory[0].get("updated_at").is_some());
    assert_eq!(exported_memory[1]["normalized_title"], "корм для кота");
    assert_eq!(exported_memory[1]["category_id"], custom_cat.id.to_string());

    let exported_items = json["items"].as_array().expect("items array");
    let exported_food = exported_items
        .iter()
        .find(|i| i["id"] == food.id.to_string())
        .expect("food item exported");
    assert_eq!(exported_food["category_id"], custom_cat.id.to_string());

    for forbidden in [
        "ЧУЖОЙ ОТДЕЛ",
        "ЧУЖОЙ МАГАЗИН",
        "чужой товар памяти",
        &foreign_cat.id.to_string(),
        &foreign_store.id.to_string(),
    ] {
        assert!(
            !text.contains(forbidden),
            "export leaked foreign data {forbidden}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_handles_digest_deliveries_and_includes_item_reminders_and_member_settings() {
    use chrono::Duration;
    use tasklerq::config::TenancyMode;
    use tasklerq::domain::models::ItemReminderMode;
    use tasklerq::domain::settings::NotificationSettingsUpdate;
    use tasklerq::storage::repositories::{notifications, users};

    let db = cli_database().await;
    let household = support::create_household(&db.pool).await;
    let actor = household.owner();
    let now = Utc::now();
    let remind_at = now + Duration::hours(2);

    // Задача с индивидуальными напоминаниями.
    let mut input = support::new_item(household.tasks_list_id, "Задача с напоминаниями");
    input.due_at = Some(now + Duration::hours(4));
    input.reminder_mode = Some(ItemReminderMode::Custom);
    input.reminder_offsets = Some(vec![60, 15]);
    input.remind_at = Some(remind_at);
    let task =
        support::create_item(&db.pool, &household, household.tasks_list_id, &actor, input).await;

    let mut conn = db.pool.acquire().await.expect("connection");
    // Обновлённые настройки уведомлений участника.
    users::update_member_notifications(
        &mut conn,
        household.household_id,
        household.owner_id,
        NotificationSettingsUpdate {
            task_reminder_offsets: Some(vec![1440, 60]),
            urgent_bypass_quiet_hours: Some(true),
            digest_skip_empty: Some(true),
            ..NotificationSettingsUpdate::default()
        },
        now,
    )
    .await
    .expect("update member notifications");

    // Запись сводки (item_id IS NULL) и напоминание по задаче в notification_deliveries.
    notifications::insert(
        &mut conn,
        &notifications::NewDelivery {
            household_id: household.household_id,
            user_id: household.owner_id,
            item_id: None,
            kind: notifications::NotificationKind::Digest,
            occurrence_key: "digest:2026-11-10",
            origin_key: None,
            replaces_message_id: None,
            scheduled_at: now,
        },
        now,
    )
    .await
    .expect("insert digest delivery");
    notifications::insert(
        &mut conn,
        &notifications::NewDelivery {
            household_id: household.household_id,
            user_id: household.owner_id,
            item_id: Some(task.id),
            kind: notifications::NotificationKind::Reminder,
            occurrence_key: "2026-11-10T12:00:00Z#m60",
            origin_key: None,
            replaces_message_id: None,
            scheduled_at: now,
        },
        now,
    )
    .await
    .expect("insert reminder delivery");
    drop(conn);

    let exported = tasklerq::admin::export(
        &db.pool,
        TenancyMode::Multi,
        Some(household.household_id),
        now,
    )
    .await
    .expect("export must succeed with digest rows (item_id IS NULL)");

    let json = serde_json::to_value(&exported).expect("serialize export");
    let exported_items = json["items"].as_array().expect("items array");
    let exported_task = exported_items
        .iter()
        .find(|i| i["id"] == task.id.to_string())
        .expect("task exported");
    assert_eq!(exported_task["reminder_mode"], "custom");
    assert_eq!(
        exported_task["reminder_offsets"],
        serde_json::json!([60, 15])
    );
    assert!(exported_task["remind_at"].is_string());
    let reminders = exported_task["reminders"]
        .as_array()
        .expect("reminders array");
    assert_eq!(reminders.len(), 1);
    assert_eq!(reminders[0]["occurrence_key"], "2026-11-10T12:00:00Z#m60");

    let exported_members = json["members"].as_array().expect("members array");
    let exported_owner = exported_members
        .iter()
        .find(|m| m["id"] == household.owner_id.to_string())
        .expect("owner exported");
    let ns = &exported_owner["settings"]["notifications"];
    assert_eq!(ns["urgent_bypass_quiet_hours"], true);
    assert_eq!(ns["digest_skip_empty"], true);
    assert_eq!(ns["task_reminder_offsets"], serde_json::json!([1440, 60]));
}
