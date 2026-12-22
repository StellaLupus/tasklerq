//! Сценарии бота от лица пользователя: онбординг, навигация и формы.

use crate::support;

use std::sync::Arc;

use chrono::{Datelike, Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use serde_json::json;
use support::telegram::{Call, FakeTelegram, Harness, assert_carrier_sent, buttons, chat_carrier};
use support::{
    TestHousehold, create_household, create_item, db, isolated_db, new_item, next_telegram_id,
    recurrence,
};
use tasklerq::config::{TenancyConfig, TenancyMode};
use tasklerq::domain::models::{
    Actor, ActorType, Field, Household, ItemPatch, ListKind, RecurrenceFreq, User, UserRole,
};
use tasklerq::rate_limit::RateLimiter;
use tasklerq::storage::repositories::{households, items, users};
use tasklerq::telegram::api::{RichMessage, TelegramApi, TelegramError};
use tasklerq::telegram::bot::model::{Action, FirstContactScreen, FormAct, Screen, Ui};
use tasklerq::telegram::bot::{Bot, Ctx, display_timezone, issue_and_render};
use tasklerq::telegram::callbacks::{self, NewToken, Scope};
use tasklerq::telegram::outbox::{self, Outgoing, Placement};
use tasklerq::telegram::rich::{button, escape};
use tasklerq::telegram::ru;
use tasklerq::telegram::update::Sender;
use tasklerq::telegram::views;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn onboarding_creates_household_once() {
    let db = db().await;
    let id = next_telegram_id();
    let mut bot = Harness::new(&db.pool, id);

    bot.text("/start").await;
    bot.assert_screen_contains("Как назовём ваше пространство");

    bot.text("Семья Ивановых").await;
    bot.assert_screen_contains("выберите часовой пояс");

    bot.press("Москва").await;
    bot.assert_screen_contains("Созданы списки «Задачи», «Покупки» и «Календарь»");

    let households: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM users u JOIN households h ON h.id = u.household_id
         WHERE u.telegram_user_id = $1 AND h.name = 'Семья Ивановых'",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await
    .expect("count");
    assert_eq!(households, 1);

    // Повторный /start не создаёт второй household и открывает меню.
    bot.text("/start").await;
    bot.assert_screen_contains("Семья Ивановых");
    bot.assert_screen_contains("📋 Задачи · 0");
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE telegram_user_id = $1")
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .expect("count");
    assert_eq!(total, 1);
}

/// Пользователь, прошедший онбординг.
async fn onboarded(pool: &sqlx::PgPool) -> Harness {
    let mut bot = Harness::new(pool, next_telegram_id());
    bot.text("/start").await;
    bot.text("Семья").await;
    bot.press("Москва").await;
    bot.press("меню").await;
    bot
}

async fn household_of(pool: &sqlx::PgPool, telegram_id: i64) -> uuid::Uuid {
    sqlx::query_scalar(
        "SELECT household_id FROM users WHERE telegram_user_id = $1 AND deleted_at IS NULL",
    )
    .bind(telegram_id)
    .fetch_one(pool)
    .await
    .expect("household")
}

async fn test_household(pool: &sqlx::PgPool, telegram_id: i64) -> TestHousehold {
    let (household_id, owner_id): (uuid::Uuid, uuid::Uuid) = sqlx::query_as(
        "SELECT household_id, id FROM users WHERE telegram_user_id = $1 AND deleted_at IS NULL",
    )
    .bind(telegram_id)
    .fetch_one(pool)
    .await
    .expect("user");
    let list = |kind: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, uuid::Uuid>(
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

/// Добавить покупку, отметить её купленной и очистить выполненные.
/// Возвращает `(item_id, list_id)`.
async fn cleared_purchase(bot: &mut Harness, title: &str) -> (uuid::Uuid, uuid::Uuid) {
    bot.press("Покупки").await;
    bot.press("Добавить").await;
    bot.text(title).await;
    set_purchase_amount(bot, "1", "л").await;
    bot.press("Сохранить").await;
    bot.press(title).await;
    bot.press("Очистить").await;

    let household = household_of(&bot.pool, bot.chat).await;
    sqlx::query_as("SELECT id, list_id FROM items WHERE household_id = $1 AND title = $2")
        .bind(household)
        .bind(title)
        .fetch_one(&bot.pool)
        .await
        .expect("cleared purchase")
}

/// Выпустить callback-токен на действие, как это делает экран.
async fn action_callback(bot: &Harness, action: Action) -> String {
    let household = household_of(&bot.pool, bot.chat).await;
    let mut conn = bot.pool.acquire().await.expect("connection");
    callbacks::issue_many(
        &mut conn,
        &[NewToken {
            telegram_user_id: bot.chat,
            household_id: Some(household),
            scope: Scope::Screen,
            action: action.name(),
            payload: serde_json::to_value(&action).expect("action payload"),
            version: None,
        }],
        bot.now,
    )
    .await
    .expect("callback should be issued")
    .remove(0)
}

fn last_toast(bot: &Harness) -> Option<String> {
    bot.fake
        .answers()
        .into_iter()
        .next_back()
        .and_then(|(_, text, _)| text)
}

/// Доставить отдельное сообщение чата (уведомление) и обновить `buried`.
async fn deliver_message(bot: &mut Harness, html: &str) {
    let mut conn = bot.pool.acquire().await.expect("conn");
    outbox::enqueue(
        &mut conn,
        bot.chat,
        &Outgoing::Message {
            html: html.to_owned(),
            rich: true,
            delete_after: None,
            disable_preview: false,
            replaces: Vec::new(),
        },
        None,
        bot.now,
    )
    .await
    .expect("enqueue")
    .expect("seq");
    bot.deliver().await;
}

/// Доставить уведомление с одной кнопкой и вернуть `(message_id, data)`.
async fn deliver_notice_button(bot: &mut Harness, label: &str, action: Action) -> (i64, String) {
    let household = household_of(&bot.pool, bot.chat).await;
    let ui = Ui::new()
        .heading("Напоминание")
        .row(vec![button(label, action)]);
    let html = {
        let mut conn = bot.pool.acquire().await.expect("conn");
        issue_and_render(
            &mut conn,
            bot.chat,
            Some(household),
            &ui,
            Scope::Notice,
            bot.now,
        )
        .await
        .expect("render notice")
    };
    deliver_message(bot, &html).await;
    let (message_id, html) = bot.latest();
    let data = buttons(&html)
        .into_iter()
        .find(|(text, _)| text.contains(label))
        .unwrap_or_else(|| panic!("button `{label}` not found in notice:\n{html}"))
        .1;
    (message_id, data)
}

fn is_alive(bot: &Harness, message_id: i64) -> bool {
    bot.fake
        .messages(bot.chat)
        .iter()
        .any(|(id, _)| *id == message_id)
}

fn has_send(calls: &[Call]) -> bool {
    calls
        .iter()
        .any(|call| matches!(call, Call::SendRich { .. } | Call::Send { .. }))
}

/// Строки outbox: `(seq, вид, message_id из payload)`.
type OutboxRow = (i64, String, Option<i64>);

async fn max_outbox_seq(bot: &Harness) -> i64 {
    sqlx::query_scalar("SELECT coalesce(max(seq), 0) FROM outbox WHERE chat_id = $1")
        .bind(bot.chat)
        .fetch_one(&bot.pool)
        .await
        .expect("max outbox seq")
}

async fn outbox_since(bot: &Harness, seq: i64) -> Vec<OutboxRow> {
    sqlx::query_as(
        "SELECT seq, kind::text AS kind,
                coalesce((payload->>'message_id')::bigint, message_id) AS message_id
         FROM outbox
         WHERE chat_id = $1 AND seq > $2
         ORDER BY seq",
    )
    .bind(bot.chat)
    .bind(seq)
    .fetch_all(&bot.pool)
    .await
    .expect("outbox rows")
}

/// Отправить текст, зная `message_id` входящего сообщения, и вернуть строки
/// outbox, появившиеся за это обновление.
async fn send_text(bot: &mut Harness, text: &str) -> (i64, Vec<OutboxRow>) {
    let name = bot.name.clone();
    let update = bot.text_update(&name, text);
    let message_id = update["message"]["message_id"]
        .as_i64()
        .expect("incoming message id");
    let before = max_outbox_seq(bot).await;
    bot.enqueue(update).await;
    bot.pump().await;
    (message_id, outbox_since(bot, before).await)
}

fn delete_seq(rows: &[OutboxRow], message_id: i64) -> i64 {
    rows.iter()
        .find(|(_, kind, id)| kind == "delete" && *id == Some(message_id))
        .unwrap_or_else(|| panic!("no delete row for incoming message {message_id}: {rows:?}"))
        .0
}

/// Id носителя, который вид чата помнит в `telegram_views.keyboard_message_id`.
async fn view_carrier_id(bot: &Harness) -> Option<i64> {
    let mut conn = bot.pool.acquire().await.expect("conn");
    views::keyboard_message_id(&mut conn, bot.chat)
        .await
        .expect("keyboard_message_id")
}

/// Сколько строк outbox чата удаляют носитель, включая пропущенные защитой.
///
/// Отправленные строки ищутся по `message_id`; пропущенный `Delete` текущего
/// носителя получает `status = 'skipped'`, `last_error = 'keyboard_carrier'`,
/// скрытый payload и NULL в `message_id`, поэтому поиск по id его не видит —
/// такие строки ищутся по `last_error`.
async fn carrier_deletes(bot: &Harness, carrier_id: i64) -> i64 {
    let by_id: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM outbox
         WHERE chat_id = $1 AND kind = 'delete'
           AND coalesce((payload->>'message_id')::bigint, message_id) = $2",
    )
    .bind(bot.chat)
    .bind(carrier_id)
    .fetch_one(&bot.pool)
    .await
    .expect("carrier deletes by message id");
    let skipped: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM outbox
         WHERE chat_id = $1 AND kind = 'delete' AND last_error = 'keyboard_carrier'",
    )
    .bind(bot.chat)
    .fetch_one(&bot.pool)
    .await
    .expect("skipped carrier deletes");
    by_id + skipped
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn navigation_edits_the_single_active_message() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.fake.clear_calls();

    bot.press("Задачи").await;
    bot.assert_screen_contains("Задачи · 0");
    bot.assert_screen_contains("Пока нет задач");
    bot.press("Назад").await;
    bot.assert_screen_contains("📋 Задачи · 0");
    bot.press("Покупки").await;
    bot.assert_screen_contains("Список покупок пуст");

    // Ни одного нового сообщения: только правки активного.
    assert!(bot.fake.sent().is_empty(), "{:?}", bot.fake.sent());
    // В чате носитель клавиатуры и активный экран.
    assert_eq!(bot.fake.messages(bot.chat).len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_form_validates_and_saves() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.press("Добавить").await;
    bot.assert_screen_contains("Как назвать задачу?");

    bot.text("Оплатить интернет").await;
    bot.assert_screen_contains("Название: Оплатить интернет");
    bot.assert_screen_contains("Список: Задачи");

    // Неверная дата: пример формата, редактор остаётся открытым.
    bot.press("Срок").await;
    bot.press("Дата и время").await;
    bot.text("когда-нибудь").await;
    bot.assert_screen_contains("Не понял срок");
    bot.assert_screen_contains("Примеры:");
    bot.text("01.01.2020").await;
    bot.assert_screen_contains("Дата уже прошла.");
    bot.text("завтра 18:30").await;
    bot.assert_screen_contains("Срок: Завтра, 18:30");

    bot.press("Приоритет").await;
    bot.press("Высокий").await;
    bot.assert_screen_contains("Приоритет: 🟠 Высокий");
    bot.press("Исполнитель").await;
    bot.press("Без исполнителя").await;
    bot.press("Теги").await;
    bot.press("Новый тег").await;
    bot.text("дом").await;
    bot.assert_screen_contains("✓ дом");
    bot.press("Применить").await;
    bot.press("Подзадачи").await;
    bot.text("Найти договор").await;
    bot.press("Применить").await;
    bot.press("Повторение").await;
    bot.press("Не повторять").await;
    bot.press("Применить").await;
    bot.assert_screen_contains("Название: Оплатить интернет");
    bot.assert_screen_contains("Срок: Завтра, 18:30");
    bot.assert_screen_contains("Теги: дом");
    bot.assert_screen_contains("Подзадачи: Найти договор");

    bot.press("Сохранить").await;
    bot.assert_screen_contains("Задачи · 1");
    bot.assert_screen_contains("Завтра");
    bot.assert_screen_contains("Оплатить интернет · завтра, 18:30");

    let household = household_of(&db.pool, bot.chat).await;
    let (priority, subtasks): (String, i64) = sqlx::query_as(
        "SELECT i.priority::text, (SELECT count(*) FROM subtasks s WHERE s.item_id = i.id)
         FROM items i WHERE i.household_id = $1",
    )
    .bind(household)
    .fetch_one(&db.pool)
    .await
    .expect("item");
    assert_eq!((priority.as_str(), subtasks), ("high", 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_title_and_long_title_are_rejected() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.press("Добавить").await;

    bot.text(&"я".repeat(201)).await;
    bot.assert_screen_contains("Название слишком длинное");
    bot.assert_screen_contains("Как назвать задачу?");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_task_from_list_uses_the_editor() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.press("Задачи").await;
    bot.press("Добавить").await;
    bot.assert_screen_contains("Как назвать задачу?");

    bot.text("Оплатить интернет").await;
    bot.assert_screen_contains("Название: Оплатить интернет");
    bot.assert_screen_contains("Список: Задачи");
    for (label, _) in bot.buttons() {
        assert!(!label.contains("Дальше"), "creation: {label}");
        assert!(!label.contains("Пропустить"), "creation: {label}");
        assert!(!label.contains("Предпросмотр"), "creation: {label}");
    }

    bot.press("Срок").await;
    bot.press("Завтра").await;
    bot.assert_screen_contains("Срок: Завтра");
    bot.assert_has_button("💾 Сохранить");

    bot.press("Сохранить").await;
    bot.assert_screen_contains("Добавлено");
    bot.assert_screen_contains("Задачи · 1");
    bot.assert_screen_contains("Оплатить интернет · завтра");

    let household = test_household(&db.pool, bot.chat).await;
    let task = task_row(&db.pool, household.household_id, "Оплатить интернет").await;
    let today = bot.now.with_timezone(&moscow()).date_naive();
    assert_eq!(task.due_date, Some(today + Duration::days(1)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_from_menu_switches_to_a_shopping_list() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.press("Добавить").await;
    bot.assert_screen_contains("Как назвать задачу?");
    bot.text("Молоко").await;
    bot.assert_screen_contains("Список: Задачи");

    bot.press("Список").await;
    bot.assert_screen_contains("В какой список?");
    let labels: Vec<String> = bot.buttons().into_iter().map(|(label, _)| label).collect();
    assert!(
        labels.iter().all(|label| !label.contains("Календарь")),
        "event lists must not be offered when creating an item: {labels:?}"
    );
    bot.press("Покупки").await;
    bot.assert_screen_contains("Количество: 1 шт");
    bot.assert_has_button("🔢 Количество");

    set_purchase_amount(&mut bot, "2", "шт").await;
    bot.assert_screen_contains("Количество: 2 шт");
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Покупки · 1");
    bot.assert_screen_contains("☐ Молоко · 2 шт");

    let household = test_household(&db.pool, bot.chat).await;
    let saved: (String, Option<f64>) = sqlx::query_as(
        "SELECT l.kind::text, i.quantity::float8
         FROM items i JOIN lists l ON l.id = i.list_id
         WHERE i.household_id = $1 AND i.title = 'Молоко' AND i.deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("purchase");
    assert_eq!(saved, ("shopping".to_owned(), Some(2.0)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_purchase_duplicate_offers_increase_and_separate() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.press("Покупки").await;
    bot.press("Добавить").await;
    bot.text("Молоко").await;
    set_purchase_amount(&mut bot, "2", "л").await;
    bot.press("Сохранить").await;
    bot.assert_screen_contains("☐ Молоко · 2 л");

    // Дубликат: увеличить количество существующей позиции.
    bot.press("Добавить").await;
    bot.text("молоко").await;
    bot.press("Единица").await;
    bot.press("л").await;
    bot.press("Сохранить").await;
    bot.assert_screen_contains("уже есть в списке (2 л)");
    bot.press("Увеличить до 3 л").await;
    bot.assert_screen_contains("☐ Молоко · 3 л");
    assert_eq!(bot.screen().matches("Молоко").count(), 1);

    // Дубликат: сохранить отдельной позицией.
    bot.press("Добавить").await;
    bot.text("молоко").await;
    bot.press("Единица").await;
    bot.press("л").await;
    bot.press("Сохранить").await;
    bot.assert_screen_contains("уже есть в списке (3 л)");
    bot.press("Добавить отдельно").await;
    bot.assert_screen_contains("Покупки · 2");

    let household = test_household(&db.pool, bot.chat).await;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items
         WHERE household_id = $1 AND lower(title) = 'молоко' AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("purchases");
    assert_eq!(count, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creating_can_be_cancelled_on_the_title_and_in_the_editor() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.press("Добавить").await;
    bot.assert_screen_contains("Как назвать задачу?");
    bot.press("Отмена").await;
    bot.assert_screen_contains("📋 Задачи · 0");

    bot.press("Задачи").await;
    bot.press("Добавить").await;
    bot.text("Не создавать").await;
    bot.assert_has_button("💾 Сохранить");
    bot.press("Отмена").await;
    bot.assert_screen_contains("Задачи · 0");
    assert!(!bot.screen().contains("Не создавать"));

    let household = test_household(&db.pool, bot.chat).await;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("items");
    assert_eq!(count, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_from_all_lists_returns_to_all_lists() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = test_household(&db.pool, bot.chat).await;
    let mut conn = db.pool.acquire().await.expect("conn");
    let work = tasklerq::storage::repositories::lists::create(
        &mut conn,
        household.household_id,
        ListKind::Tasks,
        "Работа",
        Utc::now(),
    )
    .await
    .expect("list");
    drop(conn);
    bot.text("/menu").await;

    bot.press("Все списки").await;
    bot.assert_screen_contains("Все списки");
    bot.press("Работа").await;
    bot.assert_screen_contains("Работа · 0");

    bot.press("Добавить").await;
    bot.text("Отчёт").await;
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Работа · 1");

    bot.press("Назад").await;
    bot.assert_screen_contains("Все списки");
    bot.assert_has_button("Работа");

    let list_id: uuid::Uuid =
        sqlx::query_scalar("SELECT list_id FROM items WHERE household_id = $1 AND title = 'Отчёт'")
            .bind(household.household_id)
            .fetch_one(&db.pool)
            .await
            .expect("created item");
    assert_eq!(list_id, work.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_failure_still_deletes_the_incoming_text_and_shows_a_banner() {
    let db = db().await;
    let mut bot = Harness::new(&db.pool, next_telegram_id());

    // `/settings` без household заканчивается `Fail::User` через `recover`.
    let (message_id, rows) = send_text(&mut bot, "/settings").await;

    // Удаление входящего стоит до шага и не откатывается вместе с ним.
    let deleted = delete_seq(&rows, message_id);
    let screen = rows
        .iter()
        .find(|(_, kind, _)| kind == "screen")
        .unwrap_or_else(|| panic!("no screen row after user failure: {rows:?}"))
        .0;
    assert!(
        deleted < screen,
        "the incoming message must be deleted before the screen: {rows:?}"
    );
    bot.assert_screen_contains("Сначала создайте пространство");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn free_text_offers_a_draft_and_cancel_discards_it() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.text("позвонить маме").await;
    bot.assert_screen_contains("Название: позвонить маме");
    bot.assert_screen_contains("позвонить маме");
    bot.press("Отмена").await;
    bot.assert_screen_contains("📋 Задачи · 0");

    let household = household_of(&db.pool, bot.chat).await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM items WHERE household_id = $1")
        .bind(household)
        .fetch_one(&db.pool)
        .await
        .expect("count");
    assert_eq!(count, 0);

    // Форма удалена: «Сохранить» из старого сообщения уже не сработает.
    bot.text("купить хлеб").await;
    bot.press("Сохранить").await;
    bot.assert_screen_contains("купить хлеб");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completing_from_the_card_returns_to_the_same_list_with_a_banner() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.text("Оплатить интернет").await;
    bot.press("Сохранить").await;
    bot.text("Полить цветы").await;
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Задачи · 2");

    bot.press("Оплатить интернет").await;
    let (message_id, _) = bot.active();
    bot.press("Выполнено").await;

    // Возврат в тот же список правит то же сообщение, а не присылает экран
    // результата с одной кнопкой.
    let (completed_id, html) = bot.active();
    assert_eq!(
        completed_id, message_id,
        "completion must edit the card message"
    );
    assert!(html.contains("✅ Выполнено: Оплатить интернет"), "{html}");
    assert!(html.contains("↩️ Отменить"), "{html}");
    bot.assert_screen_contains("Задачи · 1");
    bot.assert_screen_contains("Полить цветы");
    assert!(
        !buttons(&html).iter().any(|(label, _)| label == "К списку"),
        "{html}"
    );

    // Отмена возвращает задачу в список и убирает баннер.
    bot.press("Отменить").await;
    bot.assert_screen_contains("Задачи · 2");
    bot.assert_screen_contains("Оплатить интернет");
    assert!(!bot.screen().contains("✅ Выполнено"), "{}", bot.screen());
    let status: String = sqlx::query_scalar("SELECT status::text FROM items WHERE title = $1")
        .bind("Оплатить интернет")
        .fetch_one(&db.pool)
        .await
        .expect("status");
    assert_eq!(status, "open");

    // Баннер живёт до ближайшей отрисовки: переход его не показывает.
    bot.press("Оплатить интернет").await;
    bot.press("Выполнено").await;
    bot.assert_screen_contains("✅ Выполнено: Оплатить интернет");
    bot.press("Назад").await;
    assert!(!bot.screen().contains("✅ Выполнено"), "{}", bot.screen());
    bot.press("Задачи").await;
    assert!(!bot.screen().contains("✅ Выполнено"), "{}", bot.screen());
    bot.assert_screen_contains("Задачи · 1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completing_a_recurring_task_shows_the_next_occurrence() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    // Ежемесячная задача со сроком 5 ноября: следующее вхождение — 5 декабря.
    let target = Utc
        .with_ymd_and_hms(2025, 11, 5, 10, 0, 0)
        .single()
        .expect("fixed now");
    bot.advance(target - bot.now);

    let household = test_household(&db.pool, bot.chat).await;
    let actor = Actor::user(household.owner_id, UserRole::Owner);
    let mut item = new_item(household.tasks_list_id, "Платить за квартиру");
    item.due_date = Some(NaiveDate::from_ymd_opt(2025, 11, 5).expect("due date"));
    item.recurrence = Some(recurrence(RecurrenceFreq::Monthly, Vec::new()));
    create_item(&db.pool, &household, household.tasks_list_id, &actor, item).await;

    bot.press("Задачи").await;
    bot.press("Платить за квартиру").await;
    bot.press("Выполнено").await;

    bot.assert_screen_contains("✅ Выполнено: Платить за квартиру");
    bot.assert_screen_contains("Следующее: пт, 5 дек");
    bot.assert_has_button("Отменить");

    bot.press("Отменить").await;
    bot.assert_screen_contains("Задачи · 1");
    assert!(!bot.screen().contains("✅ Выполнено"), "{}", bot.screen());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_completed_state_falls_back_to_the_menu() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    sqlx::query("UPDATE telegram_views SET state = $1 WHERE chat_id = $2")
        .bind(serde_json::json!({
            "t": "completed",
            "item_id": uuid::Uuid::nil(),
            "back": {"t": "menu"},
        }))
        .bind(bot.chat)
        .execute(&db.pool)
        .await
        .expect("legacy completed state");

    let data = action_callback(&bot, Action::Refresh).await;
    let (message_id, _) = bot.active();
    bot.press_data(&data, message_id).await;

    bot.assert_screen_contains("📋 Задачи · 0");
    assert!(
        bot.fake
            .answers()
            .iter()
            .all(|(_, text, alert)| text.is_none() && !alert),
        "the legacy state must fall back without an error toast"
    );
    let state: serde_json::Value =
        sqlx::query_scalar("SELECT state FROM telegram_views WHERE chat_id = $1")
            .bind(bot.chat)
            .fetch_one(&db.pool)
            .await
            .expect("saved state");
    assert_eq!(state["t"], serde_json::json!("menu"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_add_state_falls_back_to_the_menu() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    sqlx::query("UPDATE telegram_views SET state = $1 WHERE chat_id = $2")
        .bind(serde_json::json!({"t": "add"}))
        .bind(bot.chat)
        .execute(&db.pool)
        .await
        .expect("legacy add state");

    let data = action_callback(&bot, Action::Refresh).await;
    let (message_id, _) = bot.active();
    bot.press_data(&data, message_id).await;

    bot.assert_screen_contains("📋 Задачи · 0");
    assert!(
        bot.fake
            .answers()
            .iter()
            .all(|(_, text, alert)| text.is_none() && !alert),
        "the legacy add state must fall back without an error toast"
    );
    let state: serde_json::Value =
        sqlx::query_scalar("SELECT state FROM telegram_views WHERE chat_id = $1")
            .bind(bot.chat)
            .fetch_one(&db.pool)
            .await
            .expect("saved state");
    assert_eq!(state["t"], serde_json::json!("menu"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn card_edit_accumulates_fields_until_save() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Сдать отчёт").await;
    bot.press("Сохранить").await;

    bot.press("Сдать отчёт").await;
    bot.assert_screen_contains("Приоритет: ⚪ Обычный");
    bot.assert_screen_contains("Список: Задачи");

    // Карточка — экран просмотра: поля правятся в редакторе.
    bot.press("Править").await;
    bot.press("Приоритет").await;
    bot.assert_screen_contains("Какой приоритет?");
    bot.press("Срочный").await;
    bot.assert_screen_contains("Приоритет: 🔴 Срочный");

    bot.press("Название").await;
    bot.text("Сдать отчёт за квартал").await;
    bot.assert_screen_contains("Название: Сдать отчёт за квартал");

    bot.press("Срок").await;
    bot.press("Сегодня").await;
    bot.assert_screen_contains("Срок: Сегодня");

    // До «Сохранить» карточка не показывает новых значений.
    let household = household_of(&db.pool, bot.chat).await;
    let before: (String, String) = sqlx::query_as(
        "SELECT title, priority::text FROM items WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household)
    .fetch_one(&db.pool)
    .await
    .expect("item before save");
    assert_eq!(before, ("Сдать отчёт".to_owned(), "normal".to_owned()));

    bot.press("Сохранить").await;
    bot.assert_screen_contains("Сдать отчёт за квартал");
    bot.assert_screen_contains("📅 Сегодня");
    bot.assert_screen_contains("Приоритет: 🔴 Срочный");

    // Назад возвращает список на прежнюю позицию.
    bot.press("Назад").await;
    bot.assert_screen_contains("Задачи · 1");
    bot.assert_screen_contains("🔴 срочно");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_saves_several_fields_with_one_version_and_one_event() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Несколько полей").await;
    bot.press("Сохранить").await;

    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Несколько полей").await;
    assert_eq!(item.version, 1);

    bot.press("Несколько полей").await;
    bot.press("Править").await;
    bot.press("Срок").await;
    bot.press("Завтра").await;
    bot.assert_screen_contains("Срок: Завтра");
    let name: String =
        sqlx::query_scalar("SELECT display_name FROM users WHERE telegram_user_id = $1")
            .bind(bot.chat)
            .fetch_one(&db.pool)
            .await
            .expect("name");
    bot.press("Исполнитель").await;
    bot.press(&name).await;
    bot.assert_screen_contains(&format!("Исполнитель: {name}"));

    // До «Сохранить» элемент прежний.
    let untouched = task_row(&db.pool, household.household_id, "Несколько полей").await;
    assert_eq!(untouched.version, 1);
    assert!(untouched.due_date.is_none());
    assert!(untouched.assignee.is_none());

    bot.press("Сохранить").await;
    bot.assert_screen_contains(&format!("👤 {name}"));

    let saved = task_row(&db.pool, household.household_id, "Несколько полей").await;
    let today = bot.now.with_timezone(&moscow()).date_naive();
    assert_eq!(saved.version, 2);
    assert_eq!(saved.due_date, Some(today + Duration::days(1)));
    assert_eq!(saved.assignee, Some(household.owner_id));

    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM item_events
         WHERE item_id = $1 AND event_type <> 'created'",
    )
    .bind(saved.id)
    .fetch_one(&db.pool)
    .await
    .expect("events");
    assert_eq!(events, 1, "one save must write one event");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_keeps_other_field_changes_without_a_conflict() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Разные поля").await;
    bot.press("Сохранить").await;

    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Разные поля").await;

    bot.press("Разные поля").await;
    bot.press("Править").await;
    bot.press("Срок").await;
    bot.press("Завтра").await;

    // Другой участник меняет исполнителя, пока редактор открыт.
    let mut conn = db.pool.acquire().await.expect("conn");
    items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        ItemPatch {
            assignee_user_id: Field::Value(household.owner_id),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("other assignee");

    bot.press("Сохранить").await;
    bot.assert_screen_contains("Приоритет:");
    assert!(!bot.screen().contains("Конфликт"), "{}", bot.screen());

    let saved = task_row(&db.pool, household.household_id, "Разные поля").await;
    let today = bot.now.with_timezone(&moscow()).date_naive();
    assert_eq!(saved.due_date, Some(today + Duration::days(1)));
    assert_eq!(saved.assignee, Some(household.owner_id));
    assert_eq!(saved.version, item.version + 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_conflict_offers_both_values_and_both_outcomes() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Одно поле").await;
    bot.press("Сохранить").await;

    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Одно поле").await;
    let today = bot.now.with_timezone(&moscow()).date_naive();
    let tomorrow = today + Duration::days(1);
    let other_day = today + Duration::days(5);

    bot.press("Одно поле").await;
    bot.press("Править").await;
    bot.press("Срок").await;
    bot.press("Завтра").await;
    bot.press("Название").await;
    bot.text("Наш заголовок").await;

    // Другой участник ставит свою дату.
    let mut conn = db.pool.acquire().await.expect("conn");
    items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        ItemPatch {
            due_date: Field::Value(other_day),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("other due");

    bot.press("Сохранить").await;
    bot.assert_screen_contains("Конфликт при сохранении");
    bot.assert_screen_contains("Задачи › Карточка › Конфликт при сохранении");
    bot.assert_screen_contains("Оставить мой");
    bot.assert_screen_contains("Оставить текущий");
    bot.assert_screen_contains("Мой:");
    bot.assert_screen_contains("Сейчас:");
    bot.assert_screen_contains(&ru::capitalize(
        &ru::due_label(None, Some(tomorrow), moscow(), bot.now).expect("tomorrow"),
    ));
    bot.assert_screen_contains(&ru::capitalize(
        &ru::due_label(None, Some(other_day), moscow(), bot.now).expect("other day"),
    ));
    let conflict = task_row(&db.pool, household.household_id, "Одно поле").await;
    assert_eq!(conflict.due_date, Some(other_day));
    assert_eq!(
        conflict.title, "Одно поле",
        "nothing changes before the choice"
    );

    // «Оставить текущий»: его срок остаётся, наш заголовок сохраняется.
    bot.press("Оставить текущий").await;
    let kept_current = task_row(&db.pool, household.household_id, "Наш заголовок").await;
    assert_eq!(kept_current.due_date, Some(other_day));
    assert_eq!(kept_current.version, item.version + 2);

    // Второй заход: «Оставить мой» записывает нашу дату.
    bot.press("Править").await;
    bot.press("Срок").await;
    bot.press("Завтра").await;
    let before_second = task_row(&db.pool, household.household_id, "Наш заголовок").await;
    let second_other = today + Duration::days(6);
    let mut conn = db.pool.acquire().await.expect("conn");
    items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        before_second.id,
        before_second.version,
        ItemPatch {
            due_date: Field::Value(second_other),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("other due again");
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Оставить мой");
    let conflict_version = task_row(&db.pool, household.household_id, "Наш заголовок").await;
    bot.press("Оставить мой").await;

    let mine = task_row(&db.pool, household.household_id, "Наш заголовок").await;
    assert_eq!(mine.due_date, Some(tomorrow));
    assert_eq!(
        mine.version,
        conflict_version.version + 1,
        "without new changes «Оставить мой» writes once"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeping_the_current_due_shows_it_after_a_validation_error() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Срок и исполнитель").await;
    bot.press("Сохранить").await;
    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Срок и исполнитель").await;
    let member = {
        let mut conn = db.pool.acquire().await.expect("conn");
        users::add(
            &mut conn,
            household.household_id,
            UserRole::Member,
            support::new_member("Борис"),
            &household.owner(),
            Utc::now(),
        )
        .await
        .expect("member")
    };
    let today = bot.now.with_timezone(&moscow()).date_naive();
    let tomorrow = today + Duration::days(1);
    let other_day = today + Duration::days(5);

    bot.press("Срок и исполнитель").await;
    bot.press("Править").await;
    bot.press("Срок").await;
    bot.press("Завтра").await;
    bot.press("Исполнитель").await;
    bot.press("Борис").await;

    // Другой участник меняет срок, а выбранный исполнитель исчезает: после
    // «Оставить текущий» запись упадёт на валидации исполнителя.
    let mut conn = db.pool.acquire().await.expect("conn");
    items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        ItemPatch {
            due_date: Field::Value(other_day),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("other due");
    sqlx::query("UPDATE users SET deleted_at = now() WHERE id = $1")
        .bind(member.id)
        .execute(&db.pool)
        .await
        .expect("delete member");

    bot.press("Сохранить").await;
    bot.assert_screen_contains("Конфликт при сохранении");
    bot.press("Оставить текущий").await;

    bot.assert_screen_contains("Проверьте введённые значения.");
    let current_due =
        ru::capitalize(&ru::due_label(None, Some(other_day), moscow(), bot.now).expect("other"));
    let mine =
        ru::capitalize(&ru::due_label(None, Some(tomorrow), moscow(), bot.now).expect("mine"));
    bot.assert_screen_contains(&current_due);
    assert!(
        !bot.screen().contains(&mine),
        "the editor must show the kept current due, not ours:\n{}",
        bot.screen()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_conflict_rechecks_fields_changed_while_it_is_open() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Повторный конфликт").await;
    bot.press("Сохранить").await;
    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Повторный конфликт").await;
    let member = {
        let mut conn = db.pool.acquire().await.expect("conn");
        users::add(
            &mut conn,
            household.household_id,
            UserRole::Member,
            support::new_member("Борис"),
            &household.owner(),
            Utc::now(),
        )
        .await
        .expect("member")
    };
    let today = bot.now.with_timezone(&moscow()).date_naive();
    let tomorrow = today + Duration::days(1);
    let other_day = today + Duration::days(5);

    bot.press("Повторный конфликт").await;
    bot.press("Править").await;
    bot.press("Срок").await;
    bot.press("Завтра").await;
    bot.press("Исполнитель").await;
    bot.press("Борис").await;

    // Другой участник ставит свою дату, а пока открыт экран конфликта —
    // меняет и исполнителя, которого мы тоже правили.
    let mut conn = db.pool.acquire().await.expect("conn");
    let due_change = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        ItemPatch {
            due_date: Field::Value(other_day),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("other due");
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Конфликт при сохранении");
    items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        due_change.version,
        ItemPatch {
            assignee_user_id: Field::Value(household.owner_id),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("other assignee");

    // «Оставить мой» по сроку перечитывает элемент и находит новый
    // конфликт по исполнителю: срок ещё не записан.
    bot.press("Оставить мой").await;
    bot.assert_screen_contains("Конфликт при сохранении");
    bot.assert_screen_contains("Исполнитель:");
    let during = task_row(&db.pool, household.household_id, "Повторный конфликт").await;
    assert_eq!(
        during.due_date,
        Some(other_day),
        "the due must not be written before the new conflict is resolved"
    );

    bot.press("Оставить мой").await;
    let saved = task_row(&db.pool, household.household_id, "Повторный конфликт").await;
    assert_eq!(saved.due_date, Some(tomorrow));
    assert_eq!(saved.assignee, Some(member.id));
    assert_eq!(
        saved.version,
        during.version + 1,
        "the second choice must save everything in one write"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_conflict_rechecks_the_same_field_changed_again() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Срок меняется дважды").await;
    bot.press("Сохранить").await;
    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Срок меняется дважды").await;
    let today = bot.now.with_timezone(&moscow()).date_naive();
    let tomorrow = today + Duration::days(1);
    let other_day = today + Duration::days(5);
    let third_day = today + Duration::days(6);

    bot.press("Срок меняется дважды").await;
    bot.press("Править").await;
    bot.press("Срок").await;
    bot.press("Завтра").await;

    let mut conn = db.pool.acquire().await.expect("conn");
    let first_change = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        ItemPatch {
            due_date: Field::Value(other_day),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("first due");
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Конфликт при сохранении");

    // Другой участник снова меняет то же поле, пока открыт экран конфликта.
    let second_change = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        first_change.version,
        ItemPatch {
            due_date: Field::Value(third_day),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("second due");

    // «Оставить мой» сравнивает с тем, что было на экране, и показывает
    // новый конфликт вместо записи.
    bot.press("Оставить мой").await;
    bot.assert_screen_contains("Конфликт при сохранении");
    let during = task_row(&db.pool, household.household_id, "Срок меняется дважды").await;
    assert_eq!(
        during.due_date,
        Some(third_day),
        "the newer change must not be overwritten before the new conflict is resolved"
    );
    assert_eq!(during.version, second_change.version);

    bot.press("Оставить мой").await;
    let saved = task_row(&db.pool, household.household_id, "Срок меняется дважды").await;
    assert_eq!(saved.due_date, Some(tomorrow));
    assert_eq!(saved.version, during.version + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_field_opened_from_card_reverts_on_back() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Поле из карточки назад").await;
    bot.press("Сохранить").await;
    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Поле из карточки назад").await;

    bot.press("Поле из карточки назад").await;
    bot.press("Править").await;
    bot.press("Повторение").await;
    bot.press("Каждую неделю").await;
    bot.assert_screen_contains("Повторение: Каждую неделю");

    bot.press("Назад").await;
    bot.assert_screen_contains("Повторение: нет");
    bot.assert_has_button("💾 Сохранить");
    bot.press("Сохранить").await;

    let saved = task_row(&db.pool, household.household_id, "Поле из карточки назад").await;
    assert_eq!(saved.version, item.version, "back must not change the item");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_interval_sub_screen_returns_to_recurrence() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Подэкран интервала").await;
    bot.press("Сохранить").await;
    bot.press("Подэкран интервала").await;
    bot.press("Править").await;
    bot.press("Повторение").await;
    bot.press("Каждую неделю").await;
    bot.press("Другой интервал").await;
    bot.assert_screen_contains("Повторять каждые сколько?");
    bot.assert_has_button("Каждый раз");
    bot.assert_has_button("Через раз");

    bot.press("Назад").await;
    bot.assert_screen_contains("Как часто повторять?");
    bot.assert_screen_contains("Повторение: Каждую неделю");

    // Выбор интервала кнопкой возвращает на экран повторения, как и
    // текстовый ввод: значение видно там же.
    bot.press("Другой интервал").await;
    bot.press("Через раз").await;
    bot.assert_screen_contains("Как часто повторять?");
    bot.assert_screen_contains("Каждые 2 недели");
    bot.assert_has_button("Применить");

    bot.press("Другой интервал").await;
    bot.press("Каждый раз").await;
    bot.assert_screen_contains("Как часто повторять?");
    bot.assert_screen_contains("Повторение: Каждую неделю");
    bot.assert_has_button("Применить");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_conflict_current_with_no_other_changes_writes_nothing() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Только конфликт").await;
    bot.press("Сохранить").await;
    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Только конфликт").await;

    bot.press("Только конфликт").await;
    bot.press("Править").await;
    bot.press("Название").await;
    bot.text("Наш вариант").await;

    let mut conn = db.pool.acquire().await.expect("conn");
    let other = items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        ItemPatch {
            title: Some("Вариант другого".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("other title");

    bot.press("Сохранить").await;
    bot.press("Оставить текущий").await;

    let kept = task_row(&db.pool, household.household_id, "Вариант другого").await;
    assert_eq!(
        kept.version, other.version,
        "no remaining changes, no write"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_conflict_can_show_two_fields_at_once() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Два конфликта").await;
    bot.press("Сохранить").await;
    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Два конфликта").await;
    let today = bot.now.with_timezone(&moscow()).date_naive();
    let our_day = today + Duration::days(1);
    let other_day = today + Duration::days(5);

    bot.press("Два конфликта").await;
    bot.press("Править").await;
    bot.press("Срок").await;
    bot.press("Завтра").await;
    bot.press("Название").await;
    bot.text("Наш заголовок").await;

    let mut conn = db.pool.acquire().await.expect("conn");
    items::update(
        &mut conn,
        household.household_id,
        &household.owner(),
        item.id,
        item.version,
        ItemPatch {
            title: Some("Его заголовок".into()),
            due_date: Field::Value(other_day),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        Utc::now(),
    )
    .await
    .expect("other fields");

    bot.press("Сохранить").await;
    bot.assert_screen_contains("Конфликт при сохранении");
    assert_eq!(bot.screen().matches("Мой:").count(), 2, "{}", bot.screen());
    bot.assert_screen_contains("Срок:");
    bot.assert_screen_contains("Название:");
    bot.assert_screen_contains(&ru::capitalize(
        &ru::due_label(None, Some(our_day), moscow(), bot.now).expect("our day"),
    ));
    bot.assert_screen_contains(&ru::capitalize(
        &ru::due_label(None, Some(other_day), moscow(), bot.now).expect("other day"),
    ));

    // «Назад» из конфликта возвращает в редактор, ничего не записывая.
    bot.press("Назад").await;
    bot.assert_has_button("💾 Сохранить");
    bot.assert_screen_contains("Название: Наш заголовок");
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Конфликт при сохранении");

    bot.press("Оставить текущий").await;
    let saved = task_row(&db.pool, household.household_id, "Его заголовок").await;
    assert_eq!(saved.due_date, Some(other_day));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_validation_error_keeps_the_editor_open() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Ошибка валидации").await;
    bot.press("Сохранить").await;
    let household = test_household(&db.pool, bot.chat).await;
    let member = {
        let mut conn = db.pool.acquire().await.expect("conn");
        users::add(
            &mut conn,
            household.household_id,
            UserRole::Member,
            support::new_member("Борис"),
            &household.owner(),
            Utc::now(),
        )
        .await
        .expect("member")
    };

    bot.press("Ошибка валидации").await;
    bot.press("Править").await;
    bot.press("Исполнитель").await;
    bot.press("Борис").await;
    sqlx::query("UPDATE users SET deleted_at = now() WHERE id = $1")
        .bind(member.id)
        .execute(&db.pool)
        .await
        .expect("delete member");

    bot.press("Сохранить").await;
    bot.assert_screen_contains("Проверьте введённые значения.");
    bot.assert_has_button("💾 Сохранить");
    let conversations: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation_states WHERE chat_id = $1")
            .bind(bot.chat)
            .fetch_one(&db.pool)
            .await
            .expect("conversations");
    assert_eq!(conversations, 1, "the editor must stay open");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_edit_callback_with_step_opens_the_editor() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Старый токен").await;
    bot.press("Сохранить").await;
    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Старый токен").await;
    bot.press("Старый токен").await;

    let mut conn = db.pool.acquire().await.expect("conn");
    let data = callbacks::issue_many(
        &mut conn,
        &[NewToken {
            telegram_user_id: bot.chat,
            household_id: Some(household.household_id),
            scope: Scope::Screen,
            action: "edit".to_owned(),
            payload: serde_json::json!({
                "a": "edit",
                "item_id": item.id,
                "step": "title",
                "back": {"t": "menu"},
            }),
            version: None,
        }],
        bot.now,
    )
    .await
    .expect("token")
    .remove(0);
    let (message_id, _) = bot.active();
    bot.press_data(&data, message_id).await;
    bot.assert_has_button("💾 Сохранить");
    bot.assert_screen_contains("Название: Старый токен");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_edit_button_reports_an_expired_edit() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    sqlx::query(
        "INSERT INTO conversation_states (
             chat_id, telegram_user_id, kind, data, expires_at
         )
         VALUES ($1, $1, 'edit', $2, $3)",
    )
    .bind(bot.chat)
    .bind(serde_json::json!({
        "form": "edit",
        "item_id": uuid::Uuid::nil(),
        "step": "title",
        "back": {"t": "menu"},
    }))
    .bind(bot.now + Duration::minutes(15))
    .execute(&db.pool)
    .await
    .expect("legacy edit state");

    let data = action_callback(&bot, Action::Form { act: FormAct::Save }).await;
    let (message_id, _) = bot.active();
    bot.press_data(&data, message_id).await;
    bot.assert_screen_contains("правка устарела");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_cancel_keeps_the_item_unchanged() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Отмена правки").await;
    bot.press("Сохранить").await;
    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Отмена правки").await;

    bot.press("Отмена правки").await;
    bot.press("Править").await;
    bot.press("Название").await;
    bot.text("Не сохранять").await;
    bot.press("Отмена").await;

    bot.assert_screen_contains("Отмена правки");
    assert!(!bot.screen().contains("Не сохранять"), "{}", bot.screen());
    let saved = task_row(&db.pool, household.household_id, "Отмена правки").await;
    assert_eq!(saved.version, item.version);
    let conversations: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation_states WHERE chat_id = $1")
            .bind(bot.chat)
            .fetch_one(&db.pool)
            .await
            .expect("conversations");
    assert_eq!(conversations, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_invalid_date_keeps_the_field_and_earlier_changes() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Кривая дата").await;
    bot.press("Сохранить").await;
    bot.press("Кривая дата").await;
    bot.press("Править").await;
    bot.press("Название").await;
    bot.text("Новое имя").await;
    bot.assert_screen_contains("Название: Новое имя");

    bot.press("Срок").await;
    bot.press("Дата и время").await;
    bot.text("когда-нибудь").await;
    bot.assert_screen_contains("Не понял срок");
    bot.assert_screen_contains("Примеры:");
    bot.assert_screen_contains("Название: Новое имя");

    bot.press("Назад").await;
    bot.assert_screen_contains("Когда сделать?");
    bot.assert_screen_contains("Название: Новое имя");
    bot.press("Назад").await;
    bot.assert_screen_contains("Название: Новое имя");
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Новое имя");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_date_without_time_makes_a_timed_task_all_day() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = test_household(&db.pool, bot.chat).await;
    let tz = moscow();
    let tomorrow = (bot.now + Duration::days(1))
        .with_timezone(&tz)
        .date_naive();
    let due_at = tz
        .with_ymd_and_hms(tomorrow.year(), tomorrow.month(), tomorrow.day(), 18, 0, 0)
        .single()
        .expect("local due")
        .with_timezone(&Utc);
    let mut task = new_item(household.tasks_list_id, "Со временем");
    task.due_at = Some(due_at);
    create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        task,
    )
    .await;

    bot.press("Задачи").await;
    bot.press("Со временем").await;
    bot.press("Править").await;
    bot.press("Срок").await;
    bot.press("Дата и время").await;
    let day_after_tomorrow = tomorrow + Duration::days(1);
    bot.text(&format!(
        "{:02}.{:02}",
        day_after_tomorrow.day(),
        day_after_tomorrow.month()
    ))
    .await;
    bot.press("Сохранить").await;

    let saved = task_row(&db.pool, household.household_id, "Со временем").await;
    assert_eq!(saved.due_at, None, "a date alone removes the time");
    assert_eq!(saved.due_date, Some(day_after_tomorrow));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_list_field_moves_only_between_lists_of_the_same_kind() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Перенести в список").await;
    bot.press("Сохранить").await;
    let household = test_household(&db.pool, bot.chat).await;
    let mut conn = db.pool.acquire().await.expect("conn");
    let dacha = tasklerq::storage::repositories::lists::create(
        &mut conn,
        household.household_id,
        tasklerq::domain::models::ListKind::Tasks,
        "Дача",
        Utc::now(),
    )
    .await
    .expect("list");
    drop(conn);

    bot.press("Перенести в список").await;
    bot.press("Править").await;
    bot.press("Список").await;
    let labels: Vec<String> = support::telegram::buttons(&bot.screen())
        .into_iter()
        .map(|(label, _)| label)
        .collect();
    assert!(labels.iter().any(|label| label == "Дача"), "{labels:?}");
    assert!(
        labels.iter().all(|label| !label.contains("Покупки")),
        "shopping lists must not be offered for a task: {labels:?}"
    );
    bot.press("Дача").await;
    bot.assert_screen_contains("Список: Дача");
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Список: Дача");

    let saved = task_row(&db.pool, household.household_id, "Перенести в список").await;
    let list_id: uuid::Uuid = sqlx::query_scalar("SELECT list_id FROM items WHERE id = $1")
        .bind(saved.id)
        .fetch_one(&db.pool)
        .await
        .expect("list id");
    assert_eq!(list_id, dacha.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purchase_editor_list_choice_does_not_offer_the_calendar() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.press("Покупки").await;
    bot.press("Добавить").await;
    bot.text("Молоко").await;
    bot.press("Сохранить").await;
    bot.press("Править").await;
    bot.press("Молоко").await;
    bot.press("Править").await;
    bot.press("Список").await;

    let labels: Vec<String> = support::telegram::buttons(&bot.screen())
        .into_iter()
        .map(|(label, _)| label)
        .collect();
    assert!(
        labels.iter().any(|label| label.contains("Покупки")),
        "the shopping list must stay available: {labels:?}"
    );
    assert!(
        labels.iter().all(|label| !label.contains("Календарь")),
        "event lists must not be offered for a purchase: {labels:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_can_clear_a_due_date() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = test_household(&db.pool, bot.chat).await;
    let today = bot.now.with_timezone(&moscow()).date_naive();
    let mut task = new_item(household.tasks_list_id, "Снять срок");
    task.due_date = Some(today + Duration::days(1));
    create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        task,
    )
    .await;

    bot.press("Задачи").await;
    bot.press("Снять срок").await;
    bot.press("Править").await;
    bot.press("Срок").await;
    bot.press("Без срока").await;
    bot.assert_screen_contains("Срок: без срока");
    bot.press("Сохранить").await;

    let saved = task_row(&db.pool, household.household_id, "Снять срок").await;
    assert_eq!(saved.due_at, None);
    assert_eq!(saved.due_date, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_field_answer_is_deleted_and_visible_in_the_editor() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Ответ полю").await;
    bot.press("Сохранить").await;
    bot.press("Ответ полю").await;
    bot.press("Править").await;
    bot.press("Название").await;

    let update = bot.text_update("Alice", "Позвонить маме");
    let message_id = update["message"]["message_id"]
        .as_i64()
        .expect("message id");
    bot.enqueue(update).await;
    bot.pump().await;

    let deleted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM outbox
         WHERE chat_id = $1 AND kind = 'delete'
           AND coalesce((payload->>'message_id')::bigint, message_id) = $2",
    )
    .bind(bot.chat)
    .bind(message_id)
    .fetch_one(&db.pool)
    .await
    .expect("delete");
    assert_eq!(deleted, 1);
    bot.assert_screen_contains("Название: Позвонить маме");
    bot.assert_has_button("💾 Сохранить");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_due_choice_returns_to_the_editor() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Вернуться в редактор").await;
    bot.press("Сохранить").await;
    bot.press("Вернуться в редактор").await;
    bot.press("Править").await;

    bot.press("Срок").await;
    bot.assert_screen_contains("Когда сделать?");
    bot.press("Завтра").await;
    bot.assert_screen_contains("Срок: Завтра");
    bot.assert_has_button("💾 Сохранить");
    bot.assert_has_button("🔴 Приоритет");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_recurrence_sets_weekdays_and_interval_on_one_screen() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Повторение").await;
    bot.press("Сохранить").await;
    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Повторение").await;
    let today = bot.now.with_timezone(&moscow()).date_naive();
    let today_weekday = i16::try_from(today.weekday().number_from_monday()).expect("weekday");

    bot.press("Повторение").await;
    bot.press("Править").await;
    bot.press("Повторение").await;
    bot.assert_screen_contains("Как часто повторять?");
    bot.press("Каждую неделю").await;
    match today_weekday {
        2 => press_exact(&mut bot, "пт").await,
        5 => press_exact(&mut bot, "вт").await,
        _ => {
            // Последний выбранный день снять нельзя, поэтому сначала
            // добавляем вторник, затем убираем сегодняшний день и добавляем
            // пятницу.
            press_exact(&mut bot, "вт").await;
            press_exact(
                &mut bot,
                ru::weekday_short(u32::try_from(today_weekday).unwrap_or(1)),
            )
            .await;
            press_exact(&mut bot, "пт").await;
        }
    }
    bot.press("Через раз").await;
    // Всё ещё тот же экран, без перехода на отдельные шаги.
    bot.assert_screen_contains("Как часто повторять?");
    bot.assert_has_button("Применить");
    bot.assert_screen_contains("Каждую неделю");
    bot.press("Применить").await;
    bot.assert_has_button("💾 Сохранить");
    bot.press("Сохранить").await;

    let saved = task_row(&db.pool, household.household_id, "Повторение").await;
    assert_eq!(saved.version, item.version + 1);
    let rule: (i16, Vec<i16>) =
        sqlx::query_as("SELECT recurrence_interval, recurrence_byweekday FROM items WHERE id = $1")
            .bind(saved.id)
            .fetch_one(&db.pool)
            .await
            .expect("rule");
    assert_eq!(rule, (2, vec![2, 5]));
}

fn assert_no_step_buttons(bot: &Harness, context: &str) {
    for (label, _) in bot.buttons() {
        assert!(!label.contains("Дальше"), "{context}: {label}");
        assert!(!label.contains("Пропустить"), "{context}: {label}");
    }
}

async fn walk_editor_fields(bot: &mut Harness, fields: &[&str]) {
    for field in fields {
        bot.press(field).await;
        assert_no_step_buttons(bot, field);
        bot.press("Назад").await;
        assert_no_step_buttons(bot, "editor");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_and_its_fields_have_no_step_buttons() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    // Создание задачи: поле названия, редактор и все экраны полей.
    bot.press("Добавить").await;
    assert_no_step_buttons(&bot, "title");
    bot.text("Без шагов").await;
    assert_no_step_buttons(&bot, "creation");
    walk_editor_fields(
        &mut bot,
        &[
            "Срок",
            "Приоритет",
            "Исполнитель",
            "Теги",
            "Подзадачи",
            "Повторение",
            "Описание",
            "Список",
            "Название",
        ],
    )
    .await;
    bot.press("Сохранить").await;

    // Правка существующей задачи.
    bot.press("Без шагов").await;
    bot.press("Править").await;
    assert_no_step_buttons(&bot, "edit");
    walk_editor_fields(
        &mut bot,
        &[
            "Срок",
            "Приоритет",
            "Исполнитель",
            "Теги",
            "Подзадачи",
            "Повторение",
            "Описание",
            "Список",
            "Название",
        ],
    )
    .await;
    bot.press("Отмена").await;
    bot.press("Назад").await;

    // Создание покупки: другой набор полей.
    bot.press("Добавить").await;
    bot.text("Покупка").await;
    bot.press("Список").await;
    bot.press("Покупки").await;
    assert_no_step_buttons(&bot, "purchase creation");
    walk_editor_fields(
        &mut bot,
        &[
            "Количество",
            "Единица",
            "Заметка",
            "Исполнитель",
            "Список",
            "Название",
        ],
    )
    .await;
    bot.press("Отмена").await;

    // Быстрая форма без разбора текста: тот же редактор с готовым названием.
    bot.press("Назад").await;
    bot.text("Быстрая форма").await;
    assert_no_step_buttons(&bot, "quick form");
    walk_editor_fields(
        &mut bot,
        &[
            "Срок",
            "Приоритет",
            "Исполнитель",
            "Теги",
            "Подзадачи",
            "Повторение",
            "Описание",
            "Список",
            "Название",
        ],
    )
    .await;
    bot.press("Отмена").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft_item_fields_have_no_step_buttons() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (household_id, user_id): (uuid::Uuid, uuid::Uuid) = sqlx::query_as(
        "SELECT household_id, id FROM users WHERE telegram_user_id = $1 AND deleted_at IS NULL",
    )
    .bind(bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("user");
    let draft_id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO capture_drafts (
             id, household_id, user_id, chat_id, source, mode, raw_text, parsed,
             status, expires_at
         )
         VALUES ($1, $2, $3, $4, 'telegram', 'draft', 'проверка', $5, 'pending', $6)",
    )
    .bind(draft_id)
    .bind(household_id)
    .bind(user_id)
    .bind(bot.chat)
    .bind(serde_json::json!({
        "items": [{
            "target_kind": "checklist",
            "target_list": null,
            "title": "Проверка",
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
            "recurrence": null
        }],
        "clarifications": [],
        "clarifications_answered": 0
    }))
    .bind(bot.now + Duration::hours(1))
    .execute(&db.pool)
    .await
    .expect("draft row");

    let data = action_callback(&bot, Action::DraftEdit { draft_id, index: 0 }).await;
    let (message_id, _) = bot.active();
    bot.press_data(&data, message_id).await;
    bot.assert_screen_contains("В какой список?");
    bot.press("Назад").await;

    assert_no_step_buttons(&bot, "draft item");
    walk_editor_fields(
        &mut bot,
        &[
            "Срок",
            "Приоритет",
            "Исполнитель",
            "Теги",
            "Подзадачи",
            "Повторение",
            "Описание",
            "Список",
            "Название",
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_title_field_has_no_cancel_but_a_new_one_does() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Без отмены").await;
    bot.press("Сохранить").await;
    bot.press("Без отмены").await;
    bot.press("Править").await;

    bot.press("Название").await;
    bot.assert_has_button("Назад");
    assert!(
        bot.find_button("Отмена").is_none(),
        "an existing item must not offer cancel on the title field:\n{}",
        bot.screen()
    );
    bot.press("Назад").await;

    bot.press("Отмена").await;
    bot.press("Назад").await;
    bot.press("Добавить").await;
    bot.assert_has_button("Отмена");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn back_on_the_first_title_screen_cancels_creation() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.press("Добавить").await;
    bot.assert_screen_contains("Как назвать задачу?");

    bot.press("Назад").await;

    bot.assert_screen_contains("📋 Задачи · 0");
    assert!(!bot.screen().contains("Название:"));
    let household = household_of(&db.pool, bot.chat).await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM items WHERE household_id = $1")
        .bind(household)
        .fetch_one(&db.pool)
        .await
        .expect("count");
    assert_eq!(count, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn card_edit_button_opens_the_editor_and_back_returns() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Поле карточки").await;
    bot.press("Сохранить").await;
    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Поле карточки").await;

    bot.press("Поле карточки").await;
    bot.press("Править").await;
    bot.press("Теги").await;
    bot.assert_screen_contains("Теги");
    bot.assert_has_button("Применить");
    bot.assert_has_button("⬅️ Назад");

    bot.press("Назад").await;
    bot.assert_has_button("💾 Сохранить");
    bot.assert_has_button("🔴 Приоритет");
    let unchanged = task_row(&db.pool, household.household_id, "Поле карточки").await;
    assert_eq!(unchanged.version, item.version);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_changes_purchase_quantity_and_unit_in_one_save() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.press("Покупки").await;
    bot.press("Добавить").await;
    bot.text("Молоко").await;
    set_purchase_amount(&mut bot, "2", "л").await;
    bot.press("Сохранить").await;
    bot.press("Править").await;
    bot.press("Молоко").await;
    bot.press("Править").await;

    let household = test_household(&db.pool, bot.chat).await;
    let item = task_row(&db.pool, household.household_id, "Молоко").await;

    bot.press("Количество").await;
    bot.press("3").await;
    bot.assert_screen_contains("Количество: 3 л");
    bot.press("Единица").await;
    bot.press("кг").await;
    bot.assert_screen_contains("Единица: кг");
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Количество: 3 кг");

    let saved = task_row(&db.pool, household.household_id, "Молоко").await;
    assert_eq!(saved.version, item.version + 1);
    let amount: (f64, String) =
        sqlx::query_as("SELECT quantity::float8, unit FROM items WHERE id = $1")
            .bind(saved.id)
            .fetch_one(&db.pool)
            .await
            .expect("amount");
    assert_eq!(amount, (3.0, "кг".to_owned()));
}

fn moscow() -> Tz {
    "Europe/Moscow".parse().expect("timezone")
}

/// Нажать кнопку с точной подписью (с необязательной отметкой «✓ »).
async fn press_exact(bot: &mut Harness, label: &str) {
    let (message_id, html) = bot.active();
    let data = support::telegram::buttons(&html)
        .into_iter()
        .find(|(text, _)| text.trim_start_matches("✓ ").trim() == label)
        .unwrap_or_else(|| panic!("button `{label}` not found:\n{html}"))
        .1;
    bot.press_data(&data, message_id).await;
}

/// Открыть поля количества и единицы в редакторе покупки.
async fn set_purchase_amount(bot: &mut Harness, quantity: &str, unit: &str) {
    bot.press("Количество").await;
    bot.press(quantity).await;
    bot.press("Единица").await;
    bot.press(unit).await;
}

struct TaskRow {
    id: uuid::Uuid,
    version: i32,
    due_at: Option<chrono::DateTime<Utc>>,
    due_date: Option<NaiveDate>,
    assignee: Option<uuid::Uuid>,
    title: String,
}

#[allow(clippy::type_complexity)]
async fn task_row(pool: &sqlx::PgPool, household_id: uuid::Uuid, title: &str) -> TaskRow {
    let (id, version, due_at, due_date, assignee, title): (
        uuid::Uuid,
        i32,
        Option<chrono::DateTime<Utc>>,
        Option<NaiveDate>,
        Option<uuid::Uuid>,
        String,
    ) = sqlx::query_as(
        "SELECT id, version, due_at, due_date, assignee_user_id, title
         FROM items
         WHERE household_id = $1 AND title = $2 AND deleted_at IS NULL",
    )
    .bind(household_id)
    .bind(title)
    .fetch_one(pool)
    .await
    .expect("item row");
    TaskRow {
        id,
        version,
        due_at,
        due_date,
        assignee,
        title,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_asks_for_confirmation() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Лишнее").await;
    bot.press("Сохранить").await;
    bot.press("Лишнее").await;

    bot.press("Удалить").await;
    bot.assert_screen_contains("Удалить «Лишнее»?");
    bot.press("Назад").await;
    bot.assert_screen_contains("Приоритет:");

    bot.press("Удалить").await;
    bot.press("Да, удалить").await;
    bot.assert_screen_contains("Задачи › 🗑 Удалено: Лишнее");
    bot.press("Назад").await;
    bot.assert_screen_contains("Пока нет задач");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_task_shows_undo_and_returns_it_with_its_fields() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Вернуть задачу").await;
    bot.press("Срок").await;
    bot.press("Завтра").await;
    bot.press("Приоритет").await;
    bot.press("Срочный").await;
    bot.press("Сохранить").await;
    bot.press("Вернуть задачу").await;

    bot.press("Удалить").await;
    bot.press("Да, удалить").await;
    bot.assert_screen_contains("🗑 Удалено: Вернуть задачу");
    bot.assert_has_button("Отменить");
    bot.assert_has_button("Назад");

    let household = household_of(&db.pool, bot.chat).await;
    let (item_id, deleted, due_before, priority_before): (
        uuid::Uuid,
        bool,
        Option<chrono::NaiveDate>,
        String,
    ) = sqlx::query_as(
        "SELECT id, deleted_at IS NOT NULL, due_date, priority::text FROM items
         WHERE household_id = $1 AND title = $2",
    )
    .bind(household)
    .bind("Вернуть задачу")
    .fetch_one(&db.pool)
    .await
    .expect("deleted item");
    assert!(deleted, "the task must be soft-deleted before the undo");
    assert!(due_before.is_some(), "the task must keep a due date");
    assert_eq!(priority_before, "urgent");

    bot.press("Отменить").await;
    bot.assert_screen_contains("Задачи · 1");
    bot.assert_screen_contains("Вернуть задачу");
    bot.assert_screen_contains("срочно");
    assert!(
        bot.fake
            .answers()
            .last()
            .and_then(|(_, text, _)| text.as_deref())
            .is_some_and(|text| text.contains("Возвращено: Вернуть задачу")),
        "the undo must report the restored task: {:?}",
        bot.fake.answers()
    );

    let (still_deleted, title, status, due_after, priority_after): (
        bool,
        String,
        String,
        Option<chrono::NaiveDate>,
        String,
    ) = sqlx::query_as(
        "SELECT deleted_at IS NOT NULL, title, status::text, due_date, priority::text
         FROM items WHERE household_id = $1 AND id = $2",
    )
    .bind(household)
    .bind(item_id)
    .fetch_one(&db.pool)
    .await
    .expect("restored item");
    assert!(!still_deleted, "undo must restore deleted_at");
    assert_eq!(title, "Вернуть задачу");
    assert_eq!(status, "open");
    assert_eq!(due_after, due_before, "the due date must be restored");
    assert_eq!(
        priority_after, priority_before,
        "the priority must be restored"
    );

    let undone: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM item_events WHERE item_id = $1 AND undo_of IS NOT NULL",
    )
    .bind(item_id)
    .fetch_one(&db.pool)
    .await
    .expect("undo event");
    assert_eq!(undone, 1, "the journal must record an undo_of event");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_delete_undo_reports_that_there_is_nothing_to_undo() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Одна отмена").await;
    bot.press("Сохранить").await;
    bot.press("Одна отмена").await;
    bot.press("Удалить").await;
    bot.press("Да, удалить").await;

    let household = household_of(&db.pool, bot.chat).await;
    let (item_id, list_id): (uuid::Uuid, uuid::Uuid) =
        sqlx::query_as("SELECT id, list_id FROM items WHERE household_id = $1 AND title = $2")
            .bind(household)
            .bind("Одна отмена")
            .fetch_one(&db.pool)
            .await
            .expect("deleted item");

    bot.press("Отменить").await;
    bot.assert_screen_contains("Задачи · 1");

    // Повторное нажатие после применённой отмены: действия больше нет, но
    // элемент не должен исчезнуть или откатиться ещё раз.
    let data = action_callback(
        &bot,
        Action::DeleteUndo {
            item_id,
            back: Screen::List {
                list_id,
                page: 0,
                edit: false,
                from_lists: false,
            },
        },
    )
    .await;
    let (message_id, _) = bot.active();
    bot.press_data(&data, message_id).await;

    assert_eq!(
        last_toast(&bot).as_deref(),
        Some("Нечего отменять"),
        "a repeated undo must not pretend the undo window expired"
    );
    let alive: i64 =
        sqlx::query_scalar("SELECT count(*) FROM items WHERE id = $1 AND deleted_at IS NULL")
            .bind(item_id)
            .fetch_one(&db.pool)
            .await
            .expect("item count");
    assert_eq!(alive, 1, "the restored item must stay exactly once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_delete_undo_does_not_undo_a_later_edit() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Вернуть через API").await;
    bot.press("Сохранить").await;
    bot.press("Вернуть через API").await;
    bot.press("Удалить").await;
    bot.press("Да, удалить").await;
    bot.assert_screen_contains("🗑 Удалено: Вернуть через API");

    let household = household_of(&db.pool, bot.chat).await;
    let item_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM items WHERE household_id = $1 AND title = $2")
            .bind(household)
            .bind("Вернуть через API")
            .fetch_one(&db.pool)
            .await
            .expect("deleted item");

    // Имитация API: удаление отменено и элемент изменён вне бота.
    let system = Actor::system(ActorType::System);
    let mut conn = db.pool.acquire().await.expect("connection");
    items::undo_last(&mut conn, household, &system, item_id, bot.now)
        .await
        .expect("api undo");
    let restored = items::get(&mut conn, household, item_id)
        .await
        .expect("restored item");
    items::update(
        &mut conn,
        household,
        &system,
        item_id,
        restored.version,
        ItemPatch {
            title: Some("Изменено после отмены".into()),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        bot.now,
    )
    .await
    .expect("later edit");

    // Устаревшая кнопка со старого экрана не должна откатывать это изменение.
    bot.press("Отменить").await;
    assert_eq!(
        last_toast(&bot).as_deref(),
        Some("Нечего отменять"),
        "a stale undo must not report an expired window"
    );

    let (title, deleted): (String, bool) =
        sqlx::query_as("SELECT title, deleted_at IS NOT NULL FROM items WHERE id = $1")
            .bind(item_id)
            .fetch_one(&db.pool)
            .await
            .expect("item after stale undo");
    assert_eq!(title, "Изменено после отмены");
    assert!(!deleted, "the stale undo must not restore the item");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_purchase_shows_undo_and_returns_it_to_the_list() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.press("Покупки").await;
    bot.press("Добавить").await;
    bot.text("Молоко").await;
    set_purchase_amount(&mut bot, "1", "л").await;
    bot.press("Сохранить").await;
    bot.press("Править").await;
    bot.press("Молоко").await;

    bot.press("Удалить").await;
    bot.press("Да, удалить").await;
    bot.assert_screen_contains("🗑 Удалено: Молоко");
    bot.assert_has_button("Отменить");
    bot.assert_has_button("Назад");

    let household = household_of(&db.pool, bot.chat).await;
    let item_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM items WHERE household_id = $1 AND title = $2")
            .bind(household)
            .bind("Молоко")
            .fetch_one(&db.pool)
            .await
            .expect("deleted purchase");

    bot.press("Отменить").await;
    // Карточка открыта из режима правки, поэтому возврат сохраняет его.
    bot.assert_screen_contains("Покупки · правка");
    bot.assert_screen_contains("☐ Молоко · 1 л");

    let deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM items WHERE id = $1")
            .bind(item_id)
            .fetch_one(&db.pool)
            .await
            .expect("purchase after undo");
    assert!(!deleted, "undo must restore the deleted purchase");

    let undone: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM item_events WHERE item_id = $1 AND undo_of IS NOT NULL",
    )
    .bind(item_id)
    .fetch_one(&db.pool)
    .await
    .expect("undo event");
    assert_eq!(undone, 1, "the journal must record an undo_of event");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_task_undo_after_window_reports_expiry_and_keeps_it_deleted() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Поздно отменять").await;
    bot.press("Сохранить").await;
    bot.press("Поздно отменять").await;

    bot.press("Удалить").await;
    bot.press("Да, удалить").await;
    bot.assert_screen_contains("🗑 Удалено: Поздно отменять");

    let household = household_of(&db.pool, bot.chat).await;
    let item_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM items WHERE household_id = $1 AND title = $2")
            .bind(household)
            .bind("Поздно отменять")
            .fetch_one(&db.pool)
            .await
            .expect("deleted item");

    bot.advance(Duration::minutes(11));
    bot.press("Отменить").await;
    bot.assert_screen_contains("Пока нет задач");
    assert!(
        bot.fake
            .answers()
            .last()
            .and_then(|(_, text, _)| text.as_deref())
            .is_some_and(|text| text.contains("Время отмены истекло")),
        "an expired undo must be reported: {:?}",
        bot.fake.answers()
    );

    let deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM items WHERE id = $1")
            .bind(item_id)
            .fetch_one(&db.pool)
            .await
            .expect("item after expired undo");
    assert!(deleted, "an expired undo must not restore the task");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_purchase_undo_after_window_reports_expiry_and_keeps_it_deleted() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.press("Покупки").await;
    bot.press("Добавить").await;
    bot.text("Позднее молоко").await;
    set_purchase_amount(&mut bot, "1", "л").await;
    bot.press("Сохранить").await;
    bot.press("Править").await;
    bot.press("Позднее молоко").await;

    bot.press("Удалить").await;
    bot.press("Да, удалить").await;
    bot.assert_screen_contains("🗑 Удалено: Позднее молоко");

    let household = household_of(&db.pool, bot.chat).await;
    let item_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM items WHERE household_id = $1 AND title = $2")
            .bind(household)
            .bind("Позднее молоко")
            .fetch_one(&db.pool)
            .await
            .expect("deleted purchase");

    bot.advance(Duration::minutes(11));
    bot.press("Отменить").await;
    bot.assert_screen_contains("Список покупок пуст");
    assert!(!bot.screen().contains("Позднее молоко"));
    assert_eq!(
        last_toast(&bot).as_deref(),
        Some("Время отмены истекло"),
        "an expired undo of a purchase must report expiry"
    );

    let deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM items WHERE id = $1")
            .bind(item_id)
            .fetch_one(&db.pool)
            .await
            .expect("item after expired undo");
    assert!(deleted, "an expired undo must not restore the purchase");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_purchase_back_to_list_does_not_undo() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.press("Покупки").await;
    bot.press("Добавить").await;
    bot.text("Оставить в удалённых").await;
    set_purchase_amount(&mut bot, "1", "л").await;
    bot.press("Сохранить").await;
    bot.press("Править").await;
    bot.press("Оставить в удалённых").await;

    bot.press("Удалить").await;
    bot.press("Да, удалить").await;
    bot.assert_screen_contains("🗑 Удалено: Оставить в удалённых");
    bot.press("Назад").await;
    bot.assert_screen_contains("Список покупок пуст");

    let household = household_of(&db.pool, bot.chat).await;
    let item_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM items WHERE household_id = $1 AND title = $2")
            .bind(household)
            .bind("Оставить в удалённых")
            .fetch_one(&db.pool)
            .await
            .expect("deleted item");

    let (deleted, undone): (bool, i64) = sqlx::query_as(
        "SELECT i.deleted_at IS NOT NULL,
                (SELECT count(*) FROM item_events e
                 WHERE e.item_id = i.id AND e.undo_of IS NOT NULL)
         FROM items i WHERE i.id = $1",
    )
    .bind(item_id)
    .fetch_one(&db.pool)
    .await
    .expect("item after back");
    assert!(deleted, "«Назад» must not restore the purchase");
    assert_eq!(undone, 0, "«Назад» must not write an undo event");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_clear_undo_reports_that_there_is_nothing_to_undo() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (item_id, list_id) = cleared_purchase(&mut bot, "Очищенное молоко").await;
    bot.assert_screen_contains("Убрано: 1 позиция");

    bot.press("Отменить").await;
    bot.assert_screen_contains("☑ Очищенное молоко");

    // Повторное нажатие после применённой отмены: действия больше нет, но
    // позиция не должна исчезнуть или откатиться ещё раз.
    let data = action_callback(
        &bot,
        Action::ClearUndo {
            list_id,
            item_ids: vec![item_id],
            from_lists: false,
        },
    )
    .await;
    let (message_id, _) = bot.active();
    bot.press_data(&data, message_id).await;

    assert_eq!(
        last_toast(&bot).as_deref(),
        Some("Нечего отменять"),
        "a repeated undo must not pretend the undo window expired"
    );
    let (deleted, status): (bool, String) =
        sqlx::query_as("SELECT deleted_at IS NOT NULL, status::text FROM items WHERE id = $1")
            .bind(item_id)
            .fetch_one(&db.pool)
            .await
            .expect("item after repeated undo");
    assert!(!deleted, "the restored purchase must stay restored");
    assert_eq!(status, "done", "the purchase must stay bought");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_clear_undo_does_not_undo_a_later_completion() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (item_id, list_id) = cleared_purchase(&mut bot, "Поздняя покупка").await;

    bot.press("Отменить").await;
    bot.assert_screen_contains("☑ Поздняя покупка");

    // Позиция снова открыта и отмечена купленной — это уже другое действие.
    bot.press("☑ Поздняя покупка").await;
    bot.assert_screen_contains("☐ Поздняя покупка");
    bot.press("☐ Поздняя покупка").await;
    bot.assert_screen_contains("☑ Поздняя покупка");

    let data = action_callback(
        &bot,
        Action::ClearUndo {
            list_id,
            item_ids: vec![item_id],
            from_lists: false,
        },
    )
    .await;
    let (message_id, _) = bot.active();
    bot.press_data(&data, message_id).await;

    assert_eq!(
        last_toast(&bot).as_deref(),
        Some("Нечего отменять"),
        "a stale undo must not undo a later completion"
    );
    let (deleted, status): (bool, String) =
        sqlx::query_as("SELECT deleted_at IS NOT NULL, status::text FROM items WHERE id = $1")
            .bind(item_id)
            .fetch_one(&db.pool)
            .await
            .expect("item after stale undo");
    assert!(!deleted, "the stale undo must not delete the purchase");
    assert_eq!(status, "done", "the later completion must stay in place");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_undo_after_window_reports_expiry_and_keeps_purchases_deleted() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (item_id, _) = cleared_purchase(&mut bot, "Позднее молоко").await;
    bot.assert_screen_contains("Убрано: 1 позиция");

    bot.advance(Duration::minutes(11));
    bot.press("Отменить").await;

    bot.assert_screen_contains("Список покупок пуст");
    assert!(!bot.screen().contains("Позднее молоко"));
    assert_eq!(
        last_toast(&bot).as_deref(),
        Some("Время отмены истекло"),
        "an expired clear undo must report expiry"
    );

    let deleted: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM items WHERE id = $1")
            .bind(item_id)
            .fetch_one(&db.pool)
            .await
            .expect("purchase after expired undo");
    assert!(deleted, "an expired undo must not restore the purchase");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn button_on_buried_screen_edits_it_in_place() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, _) = bot.active();

    deliver_message(&mut bot, "<p>напоминание</p>").await;
    assert_eq!(
        bot.active().0,
        anchor,
        "a notification must not move the view"
    );
    bot.fake.clear_calls();

    bot.press("Задачи").await;

    let calls = bot.fake.calls();
    assert!(
        !has_send(&calls),
        "a button on the anchor must edit it, not send a new screen: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::EditRich { id, .. } if *id == anchor)),
        "the anchor must be edited in place: {calls:?}"
    );
    assert_eq!(bot.active().0, anchor);
    // В чате носитель клавиатуры, якорь и уведомление.
    assert_eq!(bot.fake.messages(bot.chat).len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_after_notification_sends_a_new_screen_below() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, _) = bot.active();

    deliver_message(&mut bot, "<p>напоминание</p>").await;
    let (notice, _) = bot.latest();
    bot.fake.clear_calls();

    bot.text("купить молоко").await;

    let calls = bot.fake.calls();
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == anchor)),
        "the old anchor must be deleted: {calls:?}"
    );
    let (new_id, _) = bot.active();
    assert_ne!(new_id, anchor, "a buried screen must be sent anew");
    assert!(
        new_id > notice,
        "the new screen must be below the notification"
    );
    assert!(!is_alive(&bot, anchor), "the old anchor must be gone");
    assert!(is_alive(&bot, notice), "the notification must stay");
    bot.assert_screen_contains("Название: купить молоко");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notification_button_opens_a_new_screen_below() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.press("Настройки").await;
    let (anchor, _) = bot.active();

    let (notice, data) =
        deliver_notice_button(&mut bot, "🏠 Меню", Action::Go { to: Screen::Menu }).await;
    bot.fake.clear_calls();

    bot.press_data(&data, notice).await;

    let calls = bot.fake.calls();
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::SendRich { .. })),
        "a notification button must open a new screen: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == anchor)),
        "the old anchor must be deleted: {calls:?}"
    );
    let (new_id, _) = bot.active();
    assert_ne!(new_id, anchor);
    assert!(new_id > notice);
    assert!(!is_alive(&bot, anchor));
    assert!(is_alive(&bot, notice));
    bot.assert_screen_contains("📋 Задачи · 0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notice_button_on_the_anchor_message_is_not_edited_in_place() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, _) = bot.active();

    // Якорь засыпан: после него в чате есть уведомления.
    deliver_message(&mut bot, "<p>напоминание</p>").await;
    let (notice, data) =
        deliver_notice_button(&mut bot, "🏠 Меню", Action::Go { to: Screen::Menu }).await;
    bot.fake.clear_calls();

    // Кнопка уведомления нажата на сообщении с id активного якоря: область
    // токена всё равно не даёт ей править якорь на месте.
    bot.press_data(&data, anchor).await;

    let calls = bot.fake.calls();
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::SendRich { .. })),
        "a notice button must open a new screen: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::EditRich { id, .. } if *id == anchor)),
        "a notice button must not edit the anchor in place: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == anchor)),
        "the old anchor must be deleted: {calls:?}"
    );
    let (new_id, _) = bot.active();
    assert_ne!(new_id, anchor);
    assert!(is_alive(&bot, notice), "the notification must stay");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_start_and_menu_send_a_new_screen() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    for command in ["/start", "/menu"] {
        let (anchor, _) = bot.active();
        bot.fake.clear_calls();

        bot.text(command).await;

        let calls = bot.fake.calls();
        assert_eq!(
            bot.fake.sent().len(),
            1,
            "{command} must send exactly one new screen: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|call| matches!(call, Call::Delete { id, .. } if *id == anchor)),
            "{command} must delete the old anchor: {calls:?}"
        );
        let (new_id, _) = bot.active();
        assert_ne!(new_id, anchor, "{command} must not edit the old anchor");
        assert!(!is_alive(&bot, anchor));
        bot.assert_screen_contains("📋 Задачи · 0");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_sends_the_keyboard_carrier_before_the_menu() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, _) = bot.active();
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, "/menu").await;

    // В outbox носитель стоит после удаления входящего и раньше экрана меню.
    let deleted = delete_seq(&rows, message_id);
    let carrier = rows
        .iter()
        .find(|(_, kind, _)| kind == "keyboard")
        .unwrap_or_else(|| panic!("no keyboard row after /menu: {rows:?}"))
        .0;
    let screen = rows
        .iter()
        .find(|(_, kind, _)| kind == "screen")
        .unwrap_or_else(|| panic!("no screen row after /menu: {rows:?}"))
        .0;
    assert!(
        deleted < carrier && carrier < screen,
        "the carrier must be queued before the menu: {rows:?}"
    );

    // Носитель доставлен с текстом спеки и рядом «🏠 Меню» и «☀️ Сводка».
    let carrier_id = assert_carrier_sent(&bot);

    // Вызовы фейка: сначала носитель, затем меню.
    let calls = bot.fake.calls();
    let carrier_at = calls
        .iter()
        .position(|call| matches!(call, Call::SendKeyboard { .. }))
        .expect("SendKeyboard");
    let menu_at = calls
        .iter()
        .position(|call| matches!(call, Call::SendRich { .. }))
        .expect("SendRich");
    assert!(
        carrier_at < menu_at,
        "the carrier must be sent before the menu: {calls:?}"
    );

    // В чате меню приходит новым сообщением ниже носителя; якорь удалён.
    let (menu_id, _) = bot.active();
    assert!(
        menu_id > carrier_id,
        "the menu must arrive below the carrier"
    );
    assert!(!is_alive(&bot, anchor));
    bot.assert_screen_contains("📋 Задачи · 0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_without_a_household_shows_onboarding_without_the_carrier() {
    let db = db().await;
    let mut bot = Harness::new(&db.pool, next_telegram_id());
    bot.fake.clear_calls();

    let (_, rows) = send_text(&mut bot, "/menu").await;

    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "onboarding must not get a carrier: {rows:?}"
    );
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no SendKeyboard without a household"
    );
    bot.assert_screen_contains("Как назовём ваше пространство");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_sends_the_keyboard_carrier_before_the_menu() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, _) = bot.active();
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, "/start").await;

    // В outbox носитель стоит после удаления входящего и раньше экрана меню.
    let deleted = delete_seq(&rows, message_id);
    let carrier = rows
        .iter()
        .find(|(_, kind, _)| kind == "keyboard")
        .unwrap_or_else(|| panic!("no keyboard row after /start: {rows:?}"))
        .0;
    let screen = rows
        .iter()
        .find(|(_, kind, _)| kind == "screen")
        .unwrap_or_else(|| panic!("no screen row after /start: {rows:?}"))
        .0;
    assert!(
        deleted < carrier && carrier < screen,
        "the carrier must be queued before the menu: {rows:?}"
    );

    // Носитель доставлен с текстом спеки и рядом «🏠 Меню» и «☀️ Сводка».
    let carrier_id = assert_carrier_sent(&bot);

    // Вызовы фейка: сначала носитель, затем меню.
    let calls = bot.fake.calls();
    let carrier_at = calls
        .iter()
        .position(|call| matches!(call, Call::SendKeyboard { .. }))
        .expect("SendKeyboard");
    let menu_at = calls
        .iter()
        .position(|call| matches!(call, Call::SendRich { .. }))
        .expect("SendRich");
    assert!(
        carrier_at < menu_at,
        "the carrier must be sent before the menu: {calls:?}"
    );

    // В чате меню приходит новым сообщением ниже носителя; якорь удалён.
    let (menu_id, _) = bot.active();
    assert!(
        menu_id > carrier_id,
        "the menu must arrive below the carrier"
    );
    assert!(!is_alive(&bot, anchor));
    bot.assert_screen_contains("📋 Задачи · 0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_without_a_household_shows_onboarding_without_the_carrier() {
    let db = db().await;
    let mut bot = Harness::new(&db.pool, next_telegram_id());
    bot.fake.clear_calls();

    let (_, rows) = send_text(&mut bot, "/start").await;

    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "onboarding must not get a carrier: {rows:?}"
    );
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no SendKeyboard without a household"
    );
    bot.assert_screen_contains("Как назовём ваше пространство");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_creation_by_zone_text_sends_the_carrier_before_a_fresh_welcome() {
    let db = db().await;
    let mut bot = Harness::new(&db.pool, next_telegram_id());
    bot.text("/start").await;
    bot.text("Семья Ивановых").await;
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "onboarding screens must not get a carrier: {:?}",
        bot.fake.calls()
    );
    let (form_anchor, _) = bot.active();
    bot.fake.clear_calls();

    let (_, rows) = send_text(&mut bot, "Europe/Moscow").await;

    // В outbox носитель стоит раньше приветствия.
    let carrier = rows
        .iter()
        .find(|(_, kind, _)| kind == "keyboard")
        .unwrap_or_else(|| panic!("no keyboard row after household creation: {rows:?}"))
        .0;
    let screen = rows
        .iter()
        .find(|(_, kind, _)| kind == "screen")
        .unwrap_or_else(|| panic!("no screen row after household creation: {rows:?}"))
        .0;
    assert!(
        carrier < screen,
        "the carrier must be queued before the welcome: {rows:?}"
    );

    // Носитель доставлен с текстом спеки и рядом «🏠 Меню» и «☀️ Сводка».
    let carrier_id = assert_carrier_sent(&bot);

    // Приветствие — новое сообщение после носителя, не правка якоря формы.
    let calls = bot.fake.calls();
    let carrier_at = calls
        .iter()
        .position(|call| matches!(call, Call::SendKeyboard { .. }))
        .expect("SendKeyboard");
    let welcome_at = calls
        .iter()
        .position(|call| {
            matches!(call, Call::SendRich { html, .. } if html.contains("Пространство создано"))
        })
        .unwrap_or_else(|| panic!("the welcome must be sent as a new message: {calls:?}"));
    assert!(
        carrier_at < welcome_at,
        "the carrier must be sent before the welcome: {calls:?}"
    );
    assert!(
        !calls.iter().any(|call| matches!(
            call,
            Call::EditRich { id, .. } | Call::EditText { id, .. } if *id == form_anchor
        )),
        "the welcome must not edit the form anchor: {calls:?}"
    );
    let (welcome_id, _) = bot.active();
    assert_ne!(
        welcome_id, form_anchor,
        "the welcome must not reuse the anchor"
    );
    assert!(
        welcome_id > carrier_id,
        "the welcome must arrive below the carrier"
    );
    bot.assert_screen_contains("Пространство создано");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn household_creation_by_zone_button_sends_the_carrier_once_before_a_fresh_welcome() {
    let db = db().await;
    let mut bot = Harness::new(&db.pool, next_telegram_id());
    bot.text("/start").await;
    bot.text("Семья Ивановых").await;
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "onboarding screens must not get a carrier: {:?}",
        bot.fake.calls()
    );
    let (form_anchor, _) = bot.active();
    bot.fake.clear_calls();

    // Кнопка часового пояса — callback на якоре с `InPlace`: приветствие всё
    // равно должно прийти новым сообщением ниже носителя.
    bot.press("Москва").await;

    // Носитель доставлен ровно один раз, с текстом и раскладкой спеки.
    let carrier_id = assert_carrier_sent(&bot);
    let calls = bot.fake.calls();
    assert!(
        !calls.iter().any(|call| matches!(
            call,
            Call::EditRich { id, .. } | Call::EditText { id, .. } if *id == form_anchor
        )),
        "the welcome must not edit the form anchor: {calls:?}"
    );
    let carrier_at = calls
        .iter()
        .position(|call| matches!(call, Call::SendKeyboard { .. }))
        .expect("SendKeyboard");
    let welcome_at = calls
        .iter()
        .position(|call| {
            matches!(call, Call::SendRich { html, .. } if html.contains("Пространство создано"))
        })
        .unwrap_or_else(|| panic!("the welcome must be sent as a new message: {calls:?}"));
    assert!(
        carrier_at < welcome_at,
        "the carrier must be sent before the welcome: {calls:?}"
    );
    let (welcome_id, _) = bot.active();
    assert_ne!(
        welcome_id, form_anchor,
        "the welcome must not reuse the anchor"
    );
    assert!(
        welcome_id > carrier_id,
        "the welcome must arrive below the carrier"
    );
    assert!(
        !is_alive(&bot, form_anchor),
        "the form anchor must be deleted"
    );
    bot.assert_screen_contains("Пространство создано");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_button_press_returns_a_buried_menu_to_the_bottom() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, _) = bot.active();
    let (carrier_id, _) = chat_carrier(&bot);

    // Меню уехало вверх: после него три уведомления.
    for number in 1..=3 {
        deliver_message(&mut bot, &format!("<p>напоминание {number}</p>")).await;
    }
    let (notice, _) = bot.latest();
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, ru::MENU_BUTTON).await;

    // Текст кнопки удалён общим механизмом обработанных входящих, раньше экрана.
    let deleted = delete_seq(&rows, message_id);
    let screen = rows
        .iter()
        .find(|(_, kind, _)| kind == "screen")
        .unwrap_or_else(|| panic!("no screen row after the button press: {rows:?}"))
        .0;
    assert!(
        deleted < screen,
        "the button text must be deleted before the menu: {rows:?}"
    );
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "the button press must not enqueue a carrier: {rows:?}"
    );

    let calls = bot.fake.calls();
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no SendKeyboard after the button press: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == anchor)),
        "the old active screen must be deleted: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == message_id)),
        "the button text must be deleted: {calls:?}"
    );
    let (menu_id, _) = bot.active();
    assert_ne!(menu_id, anchor, "the menu must arrive as a new message");
    assert!(
        menu_id > notice,
        "the menu must arrive below the notifications"
    );
    assert!(!is_alive(&bot, anchor));
    assert!(
        is_alive(&bot, carrier_id),
        "the carrier must stay in the chat"
    );
    bot.assert_screen_contains("📋 Задачи · 0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_button_press_closes_the_editor_waiting_for_a_title() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Важное дело").await;
    bot.press("Сохранить").await;
    bot.press("Важное дело").await;
    bot.press("Править").await;
    bot.press("Название").await;
    bot.assert_screen_contains("Отправьте название сообщением");
    let (anchor, _) = bot.active();
    let household = household_of(&db.pool, bot.chat).await;
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, ru::MENU_BUTTON).await;

    delete_seq(&rows, message_id);
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "the button press must not enqueue a carrier: {rows:?}"
    );
    let forms: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation_states WHERE chat_id = $1")
            .bind(bot.chat)
            .fetch_one(&db.pool)
            .await
            .expect("conversation count");
    assert_eq!(forms, 0, "the editor form must be cleared");
    let title: String = sqlx::query_scalar(
        "SELECT title FROM items WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household)
    .fetch_one(&db.pool)
    .await
    .expect("item title");
    assert_eq!(
        title, "Важное дело",
        "the button text must not become the title"
    );
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no SendKeyboard after the button press"
    );
    let (menu_id, _) = bot.active();
    assert_ne!(menu_id, anchor, "the menu must arrive as a new message");
    assert!(!is_alive(&bot, anchor));
    bot.assert_screen_contains("📋 Задачи · 1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_button_press_with_capture_enabled_shows_the_menu() {
    let db = db().await;
    let handler = Bot::new("tasklerqbot")
        .with_llm(support::llm::capture_handle())
        .with_tenancy(tasklerq::config::TenancyMode::Multi);
    let mut bot = Harness::with_handler(
        &db.pool,
        next_telegram_id(),
        Arc::new(handler),
        FakeTelegram::new(),
    );
    bot.text("/start").await;
    bot.text("Семья").await;
    bot.press("Москва").await;
    bot.press("меню").await;
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, ru::MENU_BUTTON).await;

    delete_seq(&rows, message_id);
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "the button press must not enqueue a carrier: {rows:?}"
    );
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM capture_jobs WHERE chat_id = $1")
        .bind(bot.chat)
        .fetch_one(&db.pool)
        .await
        .expect("capture jobs");
    assert_eq!(jobs, 0, "the button text must not be parsed");
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no SendKeyboard after the button press"
    );
    bot.assert_screen_contains("📋 Задачи · 0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_word_without_the_emoji_stays_ordinary_text() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.fake.clear_calls();

    // «Меню» без эмодзи — обычное добавление, а не нажатие кнопки.
    bot.text("Меню").await;
    bot.assert_screen_contains("Название: Меню");
    assert!(
        !has_send(&bot.fake.calls()),
        "ordinary text must not send a new menu: {:?}",
        bot.fake.calls()
    );

    bot.press("Отмена").await;
    bot.fake.clear_calls();

    // Подпись кнопки с лишним текстом тоже не перехватывается.
    bot.text("🏠 Меню и ещё текст").await;
    bot.assert_screen_contains("Название: 🏠 Меню и ещё текст");
    assert!(
        !has_send(&bot.fake.calls()),
        "ordinary text must not send a new menu: {:?}",
        bot.fake.calls()
    );
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "ordinary text must not send a carrier"
    );
}

/// Сколько записей сводки у пользователя и в каком статусе.
async fn digest_deliveries(bot: &Harness) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT d.status::text, d.occurrence_key
         FROM notification_deliveries d
         JOIN users u ON u.id = d.user_id
         WHERE u.telegram_user_id = $1 AND d.kind = 'digest'
         ORDER BY d.created_at, d.id",
    )
    .bind(bot.chat)
    .fetch_all(&bot.pool)
    .await
    .expect("digest deliveries")
}

/// Сообщения сводки в outbox чата: статус, ключ и id сообщения.
async fn digest_outbox(bot: &Harness) -> Vec<(String, String, Option<i64>)> {
    sqlx::query_as(
        "SELECT status::text, dedupe_key, message_id FROM outbox
         WHERE chat_id = $1 AND dedupe_key LIKE 'notification:digest:%'
         ORDER BY seq",
    )
    .bind(bot.chat)
    .fetch_all(&bot.pool)
    .await
    .expect("digest outbox")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn digest_button_sends_a_manual_digest_without_a_new_carrier() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (carrier_id, _) = chat_carrier(&bot);
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, ru::DIGEST_KEYBOARD_BUTTON).await;

    // Текст кнопки удалён общим механизмом обработанных входящих; экрана и
    // нового носителя нет — только сообщение сводки.
    delete_seq(&rows, message_id);
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "screen"),
        "the digest button must not present a screen: {rows:?}"
    );
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "the digest button must not enqueue a carrier: {rows:?}"
    );

    let deliveries = digest_deliveries(&bot).await;
    assert_eq!(deliveries.len(), 1, "{deliveries:?}");
    assert_eq!(deliveries[0].0, "sent", "{deliveries:?}");
    assert!(
        deliveries[0].1.contains("#manual:"),
        "manual occurrence key expected: {deliveries:?}"
    );
    let outbox = digest_outbox(&bot).await;
    assert_eq!(outbox.len(), 1, "{outbox:?}");
    assert_eq!(outbox[0].0, "sent", "{outbox:?}");
    assert!(
        outbox[0].2.is_some(),
        "digest message must be sent: {outbox:?}"
    );

    let calls = bot.fake.calls();
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no SendKeyboard after the digest button: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == message_id)),
        "the button text must be deleted: {calls:?}"
    );
    assert!(
        is_alive(&bot, carrier_id),
        "the existing carrier must stay in the chat"
    );
    assert!(
        bot.latest().1.contains("☀️ На сегодня ·"),
        "the digest must arrive as the latest message: {}",
        bot.latest().1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn digest_button_closes_the_editor_waiting_for_a_title() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.text("Важное дело").await;
    bot.press("Сохранить").await;
    bot.press("Важное дело").await;
    bot.press("Править").await;
    bot.press("Название").await;
    bot.assert_screen_contains("Отправьте название сообщением");
    let household = household_of(&db.pool, bot.chat).await;
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, ru::DIGEST_KEYBOARD_BUTTON).await;

    delete_seq(&rows, message_id);
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "the digest button must not enqueue a carrier: {rows:?}"
    );
    let forms: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation_states WHERE chat_id = $1")
            .bind(bot.chat)
            .fetch_one(&db.pool)
            .await
            .expect("conversation count");
    assert_eq!(forms, 0, "the editor form must be cleared");
    let items_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(household)
    .fetch_one(&db.pool)
    .await
    .expect("items count");
    assert_eq!(items_count, 1, "the button text must not create a task");
    let titles: Vec<String> = sqlx::query_scalar(
        "SELECT title FROM items WHERE household_id = $1 AND deleted_at IS NULL ORDER BY title",
    )
    .bind(household)
    .fetch_all(&db.pool)
    .await
    .expect("item titles");
    assert_eq!(
        titles,
        vec!["Важное дело".to_owned()],
        "the button text must not become the title"
    );
    let deliveries = digest_deliveries(&bot).await;
    assert_eq!(deliveries.len(), 1, "{deliveries:?}");
    assert_eq!(deliveries[0].0, "sent", "{deliveries:?}");
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no SendKeyboard after the digest button"
    );
}

/// `None` от `request_manual_in_conn` внутри транзакции воркера откатывает
/// savepoint: частичная запись сводки и правка получателя триггером не
/// остаются в общей транзакции, а очистка формы и удаление текста коммитятся.
///
/// DDL (триггер на `notification_deliveries`) требует отдельной базы: на общей
/// он задел бы сводки параллельных тестов и подвесил их на блокировке таблицы.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn digest_button_rolls_back_the_partial_digest_when_the_recipient_disappears() {
    let db = isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    // Открытая форма: её очистка идёт в той же транзакции воркера, что и
    // запись сводки.
    bot.text("Важное дело").await;
    bot.press("Сохранить").await;
    bot.press("Важное дело").await;
    bot.press("Править").await;
    bot.press("Название").await;
    bot.assert_screen_contains("Отправьте название сообщением");

    // Мягкое удаление между первичной проверкой получателя и чтением записи:
    // вставка сводки проходит, но `recipient_alive` уже ложен, и
    // `request_manual_in_conn` возвращает `None` после частичных записей.
    sqlx::query(
        "CREATE FUNCTION delete_manual_digest_recipient() RETURNS trigger AS $$
         BEGIN
             UPDATE users SET deleted_at = now() WHERE id = NEW.user_id;
             RETURN NEW;
         END $$ LANGUAGE plpgsql",
    )
    .execute(&db.pool)
    .await
    .expect("function");
    sqlx::query(
        "CREATE TRIGGER delete_manual_digest_recipient BEFORE INSERT ON notification_deliveries
         FOR EACH ROW WHEN (NEW.kind = 'digest') EXECUTE FUNCTION delete_manual_digest_recipient()",
    )
    .execute(&db.pool)
    .await
    .expect("trigger");

    let (message_id, rows) = send_text(&mut bot, ru::DIGEST_KEYBOARD_BUTTON).await;

    sqlx::query("DROP TRIGGER delete_manual_digest_recipient ON notification_deliveries")
        .execute(&db.pool)
        .await
        .expect("drop trigger");
    sqlx::query("DROP FUNCTION delete_manual_digest_recipient()")
        .execute(&db.pool)
        .await
        .expect("drop function");

    delete_seq(&rows, message_id);
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "the digest button must not enqueue a carrier: {rows:?}"
    );
    assert!(
        digest_deliveries(&bot).await.is_empty(),
        "the partial digest row must be rolled back to the savepoint"
    );
    assert!(
        digest_outbox(&bot).await.is_empty(),
        "no digest message must be queued"
    );
    let deleted_at: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT deleted_at FROM users WHERE telegram_user_id = $1")
            .bind(bot.chat)
            .fetch_one(&db.pool)
            .await
            .expect("recipient");
    assert!(
        deleted_at.is_none(),
        "the trigger edit must be rolled back with the savepoint"
    );
    let forms: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation_states WHERE chat_id = $1")
            .bind(bot.chat)
            .fetch_one(&db.pool)
            .await
            .expect("conversation count");
    assert_eq!(forms, 0, "the editor form must be cleared");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn digest_button_with_capture_enabled_sends_the_digest_without_parsing() {
    let db = db().await;
    let handler = Bot::new("tasklerqbot")
        .with_llm(support::llm::capture_handle())
        .with_tenancy(tasklerq::config::TenancyMode::Multi);
    let mut bot = Harness::with_handler(
        &db.pool,
        next_telegram_id(),
        Arc::new(handler),
        FakeTelegram::new(),
    );
    bot.text("/start").await;
    bot.text("Семья").await;
    bot.press("Москва").await;
    bot.press("меню").await;
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, ru::DIGEST_KEYBOARD_BUTTON).await;

    delete_seq(&rows, message_id);
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "the digest button must not enqueue a carrier: {rows:?}"
    );
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM capture_jobs WHERE chat_id = $1")
        .bind(bot.chat)
        .fetch_one(&db.pool)
        .await
        .expect("capture jobs");
    assert_eq!(jobs, 0, "the button text must not be parsed");
    let deliveries = digest_deliveries(&bot).await;
    assert_eq!(deliveries.len(), 1, "{deliveries:?}");
    assert_eq!(deliveries[0].0, "sent", "{deliveries:?}");
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no SendKeyboard after the digest button"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn digest_word_without_the_emoji_stays_ordinary_text() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.fake.clear_calls();

    // «Сводка» без эмодзи — обычное добавление, а не нажатие кнопки.
    bot.text("Сводка").await;
    bot.assert_screen_contains("Название: Сводка");
    assert!(
        digest_deliveries(&bot).await.is_empty(),
        "ordinary text must not request a digest"
    );
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "ordinary text must not send a carrier"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn digest_button_without_a_household_stays_ordinary_text() {
    let db = db().await;
    let mut bot = Harness::new(&db.pool, next_telegram_id());
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, ru::DIGEST_KEYBOARD_BUTTON).await;

    delete_seq(&rows, message_id);
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "onboarding must not get a carrier: {rows:?}"
    );
    assert!(
        digest_deliveries(&bot).await.is_empty(),
        "without a household the button text must not request a digest"
    );
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no SendKeyboard without a household"
    );
    bot.assert_screen_contains("Как назовём ваше пространство");
    // Без гварда перехвата тот же текст уходит в `request_digest` →
    // `Fail::User`, и над онбордингом появляется баннер ошибки. Экран при этом
    // тот же, поэтому баннер проверяется отдельно.
    let latest = bot.latest().1;
    assert!(
        !latest.contains("отправьте /start"),
        "the missing household must not be reported as an error: {latest}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_button_press_after_exclusion_shows_onboarding_without_the_carrier() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (carrier_id, _) = chat_carrier(&bot);

    // Участника исключили из household, клавиатура у него осталась.
    sqlx::query("UPDATE users SET deleted_at = now() WHERE telegram_user_id = $1")
        .bind(bot.chat)
        .execute(&db.pool)
        .await
        .expect("exclude the member");
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, ru::MENU_BUTTON).await;

    delete_seq(&rows, message_id);
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "onboarding must not get a carrier: {rows:?}"
    );
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no SendKeyboard without a household"
    );
    assert!(
        is_alive(&bot, carrier_id),
        "the old carrier must stay in the chat"
    );
    bot.assert_screen_contains("Как назовём ваше пространство");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screen_replacement_after_a_notice_keeps_the_keyboard_carrier() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.fake.clear_calls();

    // Носитель и меню; вид чата запоминает id носителя.
    send_text(&mut bot, "/menu").await;
    let (carrier_id, _) = chat_carrier(&bot);
    let (anchor, _) = bot.active();
    assert_eq!(view_carrier_id(&bot).await, Some(carrier_id));

    // Уведомление засыпает меню: экран больше не последнее сообщение чата.
    deliver_message(&mut bot, "<p>напоминание</p>").await;
    let (notice, _) = bot.latest();
    assert_ne!(notice, anchor, "the notice must arrive below the menu");

    // Обычный текст показывает экран новым сообщением и удаляет прежний активный.
    let (message_id, rows) = send_text(&mut bot, "купить молоко").await;

    // В outbox удаление входящего, но не носителя. Прежний экран удаляет сама
    // доставка Screen (ветка Fresh/Visible+buried в outbox::deliver), а не
    // строка Delete: факт удаления проверяется ниже по вызову фейка и чату.
    delete_seq(&rows, message_id);
    assert!(
        !rows
            .iter()
            .any(|(_, kind, id)| kind == "delete" && *id == Some(carrier_id)),
        "the carrier must not be deleted: {rows:?}"
    );
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "the replacement must not enqueue a new carrier: {rows:?}"
    );
    // Во всём outbox чата нет удаления носителя, в том числе пропущенного:
    // пропущенный защитой Delete ищется по last_error, а не по message_id.
    assert_eq!(
        carrier_deletes(&bot, carrier_id).await,
        0,
        "the outbox must not delete the carrier"
    );

    // Вся цепочка «носитель → уведомление → текст»: ни одного Delete носителя.
    let calls = bot.fake.calls();
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == anchor)),
        "the old active screen must be deleted: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == carrier_id)),
        "no Delete of the carrier in the whole chain: {calls:?}"
    );
    let keyboards = calls
        .iter()
        .filter(|call| matches!(call, Call::SendKeyboard { .. }))
        .count();
    assert_eq!(keyboards, 1, "exactly one carrier in the chain: {calls:?}");

    let (new_id, _) = bot.active();
    assert_ne!(new_id, anchor, "a buried screen must be sent anew");
    assert!(
        new_id > notice,
        "the new screen must be below the notification"
    );
    assert!(!is_alive(&bot, anchor));
    assert!(is_alive(&bot, notice), "the notification must stay");
    assert!(
        is_alive(&bot, carrier_id),
        "the carrier must stay in the chat"
    );
    assert_eq!(view_carrier_id(&bot).await, Some(carrier_id));
    bot.assert_screen_contains("Название: купить молоко");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_button_after_a_notice_keeps_the_keyboard_carrier() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    bot.fake.clear_calls();

    // Носитель и меню, затем уведомление засыпает меню.
    send_text(&mut bot, "/menu").await;
    let (carrier_id, _) = chat_carrier(&bot);
    let (anchor, _) = bot.active();
    deliver_message(&mut bot, "<p>напоминание</p>").await;
    let (notice, _) = bot.latest();
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, ru::MENU_BUTTON).await;

    // Удаление текста кнопки и прежнего меню, но не носителя; нового носителя
    // нет. Прежнее меню удаляет сама доставка Screen (ветка Fresh/Visible+
    // buried в outbox::deliver), а не строка Delete outbox.
    delete_seq(&rows, message_id);
    assert!(
        !rows
            .iter()
            .any(|(_, kind, id)| kind == "delete" && *id == Some(carrier_id)),
        "the carrier must not be deleted: {rows:?}"
    );
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "keyboard"),
        "the button press must not enqueue a carrier: {rows:?}"
    );
    // Во всём outbox чата нет удаления носителя, в том числе пропущенного:
    // пропущенный защитой Delete ищется по last_error, а не по message_id.
    assert_eq!(
        carrier_deletes(&bot, carrier_id).await,
        0,
        "the outbox must not delete the carrier"
    );

    let calls = bot.fake.calls();
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == anchor)),
        "the old menu must be deleted: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == carrier_id)),
        "no Delete of the carrier: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no SendKeyboard after the button press: {calls:?}"
    );

    let (menu_id, _) = bot.active();
    assert_ne!(menu_id, anchor, "the menu must arrive as a new message");
    assert!(
        menu_id > notice,
        "the menu must arrive below the notification"
    );
    assert!(!is_alive(&bot, anchor));
    assert!(
        is_alive(&bot, carrier_id),
        "the carrier must stay in the chat"
    );
    assert_eq!(view_carrier_id(&bot).await, Some(carrier_id));
    bot.assert_screen_contains("📋 Задачи · 0");
}

/// Трактовка носителя в фейке: id запоминается при отправке, а не ищется по
/// тексту; `messages` включает носитель в картину чата, `sent` — нет.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fake_tracks_the_carrier_by_id_not_by_text() {
    let fake = FakeTelegram::new();
    let rows = vec![vec![
        ru::MENU_BUTTON.to_owned(),
        ru::DIGEST_KEYBOARD_BUTTON.to_owned(),
    ]];
    let text = escape(ru::KEYBOARD_CARRIER_TEXT);
    let carrier_id = fake
        .send_keyboard_message(7, &text, &rows)
        .await
        .expect("carrier");
    // Двойник с тем же текстом, отправленный обычным сообщением, — не носитель.
    let twin_id = fake.send_message(7, &text, false).await.expect("twin");
    let screen_id = fake
        .send_rich_message(
            7,
            &RichMessage {
                html: "<p>экран</p>".to_owned(),
            },
        )
        .await
        .expect("screen");

    assert_eq!(fake.carriers(7), vec![(carrier_id, text.clone())]);
    assert!(fake.carriers(8).is_empty());
    // Честная картина чата: носитель, двойник и экран.
    assert_eq!(fake.messages(7).len(), 3);
    assert!(
        !fake
            .sent()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "sent() must not contain the carrier: {:?}",
        fake.sent()
    );

    fake.delete_message(7, carrier_id)
        .await
        .expect("delete carrier");
    assert!(
        fake.carriers(7).is_empty(),
        "a deleted carrier must be forgotten"
    );
    assert_eq!(fake.messages(7).len(), 2);
    assert!(fake.messages(7).iter().any(|(id, _)| *id == twin_id));
    assert!(fake.messages(7).iter().any(|(id, _)| *id == screen_id));
}

/// Носитель не считается экраном: когда он остался последним живым сообщением
/// чата, `latest()` не возвращает его вместо экрана.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[should_panic(expected = "chat should have a message")]
async fn latest_does_not_return_the_carrier_as_a_screen() {
    let db = db().await;
    let bot = onboarded(&db.pool).await;
    let (screen_id, _) = bot.active();
    bot.fake
        .delete_message(bot.chat, screen_id)
        .await
        .expect("delete the screen");
    bot.latest();
}

/// Контекст для прямых проверок контракта [`Ctx::present`]: флаг носителя
/// выставлен, размещение — по умолчанию.
fn present_ctx<'a>(
    conn: &'a mut sqlx::PgConnection,
    chat: i64,
    user: Option<User>,
    household: Option<Household>,
) -> Ctx<'a> {
    let sender = match &user {
        Some(user) => Sender {
            id: user.telegram_user_id,
            display_name: user.display_name.clone(),
            username: user.username.clone(),
        },
        None => Sender {
            id: chat,
            display_name: "Ann".into(),
            username: None,
        },
    };
    let tz = display_timezone(user.as_ref(), household.as_ref());
    Ctx {
        conn,
        now: Utc::now(),
        bot_username: "tasklerqbot",
        chat_id: chat,
        sender,
        user,
        household,
        tz,
        toast: None,
        banner: None,
        placement: Placement::Visible,
        carrier_pending: true,
        llm_capture: false,
        tenancy: TenancyConfig {
            mode: TenancyMode::Multi,
            bootstrap_owner: None,
        },
        audit: None,
        recovery_limit: Arc::new(RateLimiter::new(3)),
    }
}

/// Контракт `present`: без участника носитель не ставится и флаг не тратится.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn present_keeps_the_carrier_flag_without_a_member() {
    let db = db().await;
    let chat = next_telegram_id();
    let mut conn = db.pool.acquire().await.expect("connection");
    let mut ctx = present_ctx(&mut conn, chat, None, None);

    ctx.present(Screen::FirstContact(FirstContactScreen::AskInvite))
        .await
        .expect("first contact screen");

    assert!(
        ctx.carrier_pending,
        "an onboarding screen must not spend the flag"
    );
    assert_eq!(
        ctx.placement,
        Placement::Visible,
        "the placement must stay untouched"
    );
    let keyboards: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outbox WHERE chat_id = $1 AND kind = 'keyboard'")
            .bind(chat)
            .fetch_one(&db.pool)
            .await
            .expect("keyboard rows");
    assert_eq!(keyboards, 0, "no carrier without a member");
}

/// Контракт `present`: экраны кроме `Menu`/`Welcome` не тратят флаг,
/// когда у чата уже записан носитель клавиатуры.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn present_keeps_the_carrier_flag_on_other_screens() {
    let db = db().await;
    let home = create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");
    let user = users::get(&mut conn, home.household_id, home.owner_id)
        .await
        .expect("user");
    let household = households::get(&mut conn, home.household_id)
        .await
        .expect("household");
    let chat = next_telegram_id();
    views::set_keyboard_message(&mut conn, chat, 9001, Utc::now())
        .await
        .expect("existing carrier");
    let mut ctx = present_ctx(&mut conn, chat, Some(user), Some(household));

    ctx.present(Screen::Settings)
        .await
        .expect("settings screen");

    assert!(
        ctx.carrier_pending,
        "only Menu and Welcome spend the carrier flag"
    );
    assert_eq!(
        ctx.placement,
        Placement::Visible,
        "the placement must stay untouched"
    );
    let keyboards: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outbox WHERE chat_id = $1 AND kind = 'keyboard'")
            .bind(chat)
            .fetch_one(&db.pool)
            .await
            .expect("keyboard rows");
    assert_eq!(keyboards, 0, "the carrier belongs to Menu and Welcome only");
}

/// Старый чат активного участника без `keyboard_message_id`: inline-клик один
/// раз присылает первичный носитель и ниже него запрошенный экран, а
/// последующие переходы по экранам новый носитель не присылают.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_chat_without_carrier_gets_it_once_on_inline_click() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (old_anchor, _) = bot.active();
    sqlx::query("UPDATE telegram_views SET keyboard_message_id = NULL WHERE chat_id = $1")
        .bind(bot.chat)
        .execute(&db.pool)
        .await
        .expect("clear keyboard_message_id");
    bot.fake.clear_calls();

    bot.press("Задачи").await;

    let calls = bot.fake.calls();
    let keyboard_pos = calls
        .iter()
        .position(|call| matches!(call, Call::SendKeyboard { .. }))
        .unwrap_or_else(|| panic!("expected primary keyboard carrier: {calls:?}"));
    let screen_pos = calls
        .iter()
        .position(|call| matches!(call, Call::SendRich { id, .. } if *id != old_anchor))
        .unwrap_or_else(|| panic!("expected fresh screen below carrier: {calls:?}"));
    assert!(
        keyboard_pos < screen_pos,
        "carrier must be sent before the fresh screen: {calls:?}"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| matches!(call, Call::SendKeyboard { .. }))
            .count(),
        1,
        "exactly one carrier must be sent: {calls:?}"
    );
    let mut conn = db.pool.acquire().await.expect("conn");
    assert!(
        views::keyboard_message_id(&mut conn, bot.chat)
            .await
            .expect("keyboard_message_id")
            .is_some(),
        "keyboard_message_id must be recorded after delivery"
    );
    drop(conn);

    // Последующие переходы по экранам новый носитель не присылают.
    bot.fake.clear_calls();
    bot.press("Назад").await;
    bot.press("Настройки").await;
    let next_calls = bot.fake.calls();
    assert!(
        !next_calls
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "subsequent screen transitions must not send another carrier: {next_calls:?}"
    );
}

/// Старый чат без `keyboard_message_id`: текст «🏠 Меню» один раз присылает
/// первичный носитель и ниже него главное меню.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_chat_without_carrier_gets_it_once_on_menu_button_text() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    sqlx::query("UPDATE telegram_views SET keyboard_message_id = NULL WHERE chat_id = $1")
        .bind(bot.chat)
        .execute(&db.pool)
        .await
        .expect("clear keyboard_message_id");
    bot.fake.clear_calls();

    bot.text(ru::MENU_BUTTON).await;

    let calls = bot.fake.calls();
    let keyboard_pos = calls
        .iter()
        .position(|call| matches!(call, Call::SendKeyboard { .. }))
        .unwrap_or_else(|| panic!("expected primary keyboard carrier on menu text: {calls:?}"));
    let screen_pos = calls
        .iter()
        .position(|call| matches!(call, Call::SendRich { .. }))
        .unwrap_or_else(|| panic!("expected fresh menu below carrier: {calls:?}"));
    assert!(
        keyboard_pos < screen_pos,
        "carrier must be sent before the main menu: {calls:?}"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| matches!(call, Call::SendKeyboard { .. }))
            .count(),
        1,
        "exactly one carrier must be sent: {calls:?}"
    );
    let mut conn = db.pool.acquire().await.expect("conn");
    assert!(
        views::keyboard_message_id(&mut conn, bot.chat)
            .await
            .expect("keyboard_message_id")
            .is_some()
    );
    drop(conn);

    // Повторное нажатие «🏠 Меню» новый носитель не шлёт.
    bot.fake.clear_calls();
    bot.text(ru::MENU_BUTTON).await;
    assert!(
        !bot.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "menu button with recorded carrier must not send another carrier"
    );
}

/// Два экранных действия подряд в чате без носителя до доставки `outbox`
/// ставят в очередь не более одной строки `kind = 'keyboard'`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_screen_actions_before_outbox_delivery_enqueue_at_most_one_carrier() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, _) = bot.active();
    sqlx::query("UPDATE telegram_views SET keyboard_message_id = NULL WHERE chat_id = $1")
        .bind(bot.chat)
        .execute(&db.pool)
        .await
        .expect("clear keyboard_message_id");

    let first_data = action_callback(
        &bot,
        Action::Go {
            to: Screen::Settings,
        },
    )
    .await;
    let second_data = action_callback(&bot, Action::Go { to: Screen::Menu }).await;
    let u1 = bot.callback_update("Alice", &first_data, anchor);
    let u2 = bot.callback_update("Alice", &second_data, anchor);
    bot.fake.clear_calls();

    bot.enqueue(u1).await;
    bot.enqueue(u2).await;
    bot.process_updates().await;

    let pending_keyboards: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM outbox WHERE chat_id = $1 AND status = 'pending' AND kind = 'keyboard'",
    )
    .bind(bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("pending keyboard count");
    assert_eq!(
        pending_keyboards, 1,
        "two rapid screen actions before delivery must enqueue at most one carrier"
    );

    bot.deliver().await;
    assert_eq!(
        bot.fake
            .calls()
            .iter()
            .filter(|call| matches!(call, Call::SendKeyboard { .. }))
            .count(),
        1,
        "only one carrier must be delivered"
    );
    let mut conn = db.pool.acquire().await.expect("conn");
    assert!(
        views::keyboard_message_id(&mut conn, bot.chat)
            .await
            .expect("keyboard_message_id")
            .is_some()
    );
}

/// Параллельные транзакции `Ctx::present` в чате без носителя сериализуются
/// `pg_advisory_xact_lock(KEYBOARD_LOCK_CLASS, chat_hash)` и ставят в `outbox`
/// ровно одну строку `kind = 'keyboard'`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_present_without_carrier_enqueues_single_keyboard() {
    let db = db().await;
    let home = create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");
    let user = users::get(&mut conn, home.household_id, home.owner_id)
        .await
        .expect("user");
    let household = households::get(&mut conn, home.household_id)
        .await
        .expect("household");
    drop(conn);

    let chat = next_telegram_id();
    let workers = 4;
    let barrier = Arc::new(tokio::sync::Barrier::new(workers));
    let mut tasks = Vec::with_capacity(workers);

    for _ in 0..workers {
        let pool = db.pool.clone();
        let user = user.clone();
        let household = household.clone();
        let barrier = Arc::clone(&barrier);
        tasks.push(tokio::spawn(async move {
            let mut tx = pool.begin().await.expect("begin tx");
            barrier.wait().await;
            let mut ctx = present_ctx(&mut tx, chat, Some(user), Some(household));
            ctx.carrier_pending = false;
            ctx.present(Screen::Settings)
                .await
                .expect("present settings");
            tx.commit().await.expect("commit tx");
        }));
    }

    for task in tasks {
        task.await.expect("worker task");
    }

    let keyboards: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM outbox WHERE chat_id = $1 AND status = 'pending' AND kind = 'keyboard'",
    )
    .bind(chat)
    .fetch_one(&db.pool)
    .await
    .expect("keyboard count");
    assert_eq!(
        keyboards, 1,
        "concurrent Ctx::present calls must serialize on advisory lock and enqueue one carrier"
    );
}

/// Чат с уже записанным `keyboard_message_id IS NOT NULL`: inline-клик и текст
/// «🏠 Меню» не ставят новый носитель.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_with_recorded_carrier_does_not_enqueue_new_carrier_on_click_or_menu_button() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("conn");
    let initial_carrier = views::keyboard_message_id(&mut conn, bot.chat)
        .await
        .expect("keyboard_message_id")
        .expect("onboarded chat must have recorded carrier");
    drop(conn);
    bot.fake.clear_calls();

    bot.press("Задачи").await;
    bot.text(ru::MENU_BUTTON).await;

    let calls = bot.fake.calls();
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no new carrier must be sent when keyboard_message_id is set: {calls:?}"
    );
    let mut conn = db.pool.acquire().await.expect("conn");
    assert_eq!(
        views::keyboard_message_id(&mut conn, bot.chat)
            .await
            .expect("keyboard_message_id"),
        Some(initial_carrier),
        "recorded carrier id must remain unchanged"
    );
}

/// Ошибка `Fail::User` в `screens::build` в чате без `keyboard_message_id` не
/// оставляет осиротевший `Outgoing::Keyboard` в `outbox`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn present_build_user_error_does_not_leave_orphaned_carrier_in_outbox() {
    let db = db().await;
    let home = create_household(&db.pool).await;
    let mut conn = db.pool.acquire().await.expect("connection");
    let user = users::get(&mut conn, home.household_id, home.owner_id)
        .await
        .expect("user");
    let household = households::get(&mut conn, home.household_id)
        .await
        .expect("household");
    let chat = next_telegram_id();
    let mut ctx = present_ctx(&mut conn, chat, Some(user), Some(household));
    ctx.carrier_pending = false;

    let err = ctx
        .present(Screen::Item {
            item_id: uuid::Uuid::new_v4(),
            back: Box::new(Screen::Menu),
            completion_id: None,
        })
        .await
        .expect_err("missing item must fail to build");
    assert!(
        matches!(err, tasklerq::telegram::bot::Fail::User(_)),
        "expected Fail::User, got {err:?}"
    );

    let keyboards: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outbox WHERE chat_id = $1 AND kind = 'keyboard'")
            .bind(chat)
            .fetch_one(&db.pool)
            .await
            .expect("keyboard rows");
    assert_eq!(
        keyboards, 0,
        "build failure must not leave an orphaned keyboard carrier in outbox"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_sends_a_new_screen_when_edit_would_succeed() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, _) = bot.active();
    let buried: bool = sqlx::query_scalar("SELECT buried FROM telegram_views WHERE chat_id = $1")
        .bind(bot.chat)
        .fetch_one(&db.pool)
        .await
        .expect("view");
    assert!(
        !buried,
        "the active screen must not be buried before /start"
    );

    // Telegram принимает правку: бот не может узнать, что пользователь удалил
    // сообщение только у себя.
    bot.fake.clear_calls();

    bot.text("/start").await;

    let calls = bot.fake.calls();
    assert_eq!(
        bot.fake.sent().len(),
        1,
        "/start must send a new screen even when an edit would be accepted: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == anchor)),
        "the old anchor must be deleted: {calls:?}"
    );
    assert_ne!(bot.active().0, anchor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screen_is_sent_even_when_the_old_anchor_cannot_be_deleted() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, old_html) = bot.active();

    bot.fake
        .reject_deletes(Some(TelegramError::MessageUndeletable));
    bot.fake.clear_calls();

    bot.text("/start").await;

    let calls = bot.fake.calls();
    assert_eq!(bot.fake.sent().len(), 1, "{calls:?}");
    let (new_id, _) = bot.active();
    assert_ne!(new_id, anchor);
    assert!(is_alive(&bot, anchor), "the old anchor stays in the chat");
    bot.assert_screen_contains("📋 Задачи · 0");

    // Кнопка старого сообщения обрабатывается как устаревшая.
    let data = buttons(&old_html)
        .into_iter()
        .find(|(label, _)| label.contains("Задачи"))
        .expect("task button on the old screen")
        .1;
    bot.fake.clear_calls();
    bot.press_data(&data, anchor).await;

    let calls = bot.fake.calls();
    assert!(
        !has_send(&calls),
        "a stale button must not send a screen: {calls:?}"
    );
    assert!(
        bot.fake
            .answers()
            .last()
            .and_then(|(_, text, _)| text.as_deref())
            .is_some_and(|text| text.contains("устарело")),
        "a stale button must answer with a toast: {:?}",
        bot.fake.answers()
    );
    // Действие не выполнилось: остались в меню, а не в списке задач.
    assert_eq!(bot.active().0, new_id);
    bot.assert_screen_contains("📋 Задачи · 0");
    assert!(!bot.screen().contains("Пока нет задач"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_on_visible_screen_edits_it_in_place() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, _) = bot.active();
    bot.fake.clear_calls();

    bot.text("купить молоко").await;

    let calls = bot.fake.calls();
    assert!(
        !has_send(&calls),
        "text on the visible screen must edit it: {calls:?}"
    );
    assert_eq!(bot.active().0, anchor);
    // В чате носитель клавиатуры и активный экран.
    assert_eq!(bot.fake.messages(bot.chat).len(), 2);
    bot.assert_screen_contains("Название: купить молоко");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incoming_text_is_deleted_before_the_screen_is_edited() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, _) = bot.active();
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, "купить молоко").await;

    let delete = delete_seq(&rows, message_id);
    let screen = rows
        .iter()
        .find(|(_, kind, _)| kind == "screen")
        .expect("the update must enqueue a screen")
        .0;
    assert!(
        delete < screen,
        "the incoming message must be deleted before the screen: {rows:?}"
    );

    let calls = bot.fake.calls();
    let deleted_at = calls
        .iter()
        .position(|call| matches!(call, Call::Delete { id, .. } if *id == message_id))
        .unwrap_or_else(|| panic!("the incoming message must be deleted: {calls:?}"));
    let edited_at = calls
        .iter()
        .position(|call| matches!(call, Call::EditRich { id, .. } if *id == anchor))
        .unwrap_or_else(|| panic!("the active screen must be edited: {calls:?}"));
    assert!(
        deleted_at < edited_at,
        "the delete must be delivered before the edit: {calls:?}"
    );
    assert_eq!(bot.active().0, anchor);
    bot.assert_screen_contains("Название: купить молоко");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_kind_of_incoming_text_is_deleted() {
    let db = db().await;

    // Команда у ещё не зарегистрированного пользователя.
    let mut newcomer = Harness::new(&db.pool, next_telegram_id());
    let (message_id, rows) = send_text(&mut newcomer, "/start").await;
    delete_seq(&rows, message_id);
    newcomer.assert_screen_contains("Как назовём ваше пространство");

    let mut bot = onboarded(&db.pool).await;

    // `/help` остаётся отдельным сообщением, но команда тоже удаляется.
    let (message_id, rows) = send_text(&mut bot, "/help").await;
    delete_seq(&rows, message_id);
    assert!(
        rows.iter().any(|(_, kind, _)| kind == "message"),
        "/help must stay a separate message: {rows:?}"
    );
    bot.assert_latest_contains("удаляю из чата после обработки");
    bot.assert_latest_contains("возвращает меню вниз чата — как /start или /menu");

    // Ответ на поле редактора.
    bot.press("Добавить").await;
    let (message_id, rows) = send_text(&mut bot, "Оплатить интернет").await;
    delete_seq(&rows, message_id);
    bot.assert_screen_contains("Название: Оплатить интернет");

    // Текст на разбор.
    let id = next_telegram_id();
    let handler = Bot::new("tasklerqbot")
        .with_llm(support::llm::capture_handle())
        .with_tenancy(tasklerq::config::TenancyMode::Multi);
    let mut parser = Harness::with_handler(&db.pool, id, Arc::new(handler), FakeTelegram::new());
    parser.text("/start").await;
    parser.text("Семья").await;
    parser.press("Москва").await;
    parser.press("меню").await;
    let (message_id, rows) = send_text(&mut parser, "купить молоко").await;
    delete_seq(&rows, message_id);
    parser.assert_screen_contains("Разбираю сообщение");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn help_text_is_a_stable_snapshot() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.text("/help").await;

    let expected = concat!(
        "Я помогаю вести задачи и покупки всей семьёй.\n\n",
        "Напишите, что нужно сделать: с включённым разбором я разделю текст на задачи и покупки и покажу черновик, а без разбора или когда разбор не удался открою редактор с этим текстом в названии.\n\n",
        "По экранам можно ходить кнопками «⬅️ Назад» и «🏠 Меню» внутри сообщений; хлебные крошки в заголовке показывают путь.\n\n",
        "Ваши сообщения я удаляю из чата после обработки. Кнопка «🏠 Меню» внизу, под полем ввода, возвращает меню вниз чата — как /start или /menu; кнопка «☀️ Сводка» рядом с ней присылает сводку на сегодня по запросу.\n\n",
        "/menu — главное меню\n",
        "/settings — настройки\n",
        "/cancel — отменить текущее действие\n",
        "/help — эта справка",
    );
    assert_eq!(bot.latest().1, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_delete_keeps_the_result_and_sends_the_next_screen_below() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, _) = bot.active();
    bot.fake
        .reject_deletes(Some(TelegramError::MessageUndeletable));

    send_text(&mut bot, "купить молоко").await;

    let status: String = sqlx::query_scalar(
        "SELECT status::text FROM outbox
         WHERE chat_id = $1 AND kind = 'delete'
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("delete row");
    assert_eq!(status, "skipped", "an undeletable message is not an error");

    bot.assert_screen_contains("Название: купить молоко");
    let (new_id, _) = bot.active();
    assert_ne!(new_id, anchor, "a buried screen must be sent anew");
    assert!(new_id > anchor, "the new screen must be below the old one");
    assert!(is_alive(&bot, anchor), "the old anchor stays in the chat");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_command_is_a_banner_without_a_message() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, _) = bot.active();
    bot.fake.clear_calls();

    let (message_id, rows) = send_text(&mut bot, "/nonsense").await;

    delete_seq(&rows, message_id);
    assert!(
        !rows.iter().any(|(_, kind, _)| kind == "message"),
        "an unknown command must not send a message: {rows:?}"
    );
    bot.assert_screen_contains("Не знаю такой команды");
    assert_eq!(
        bot.active().0,
        anchor,
        "the current screen must be redrawn in place"
    );
    assert!(!has_send(&bot.fake.calls()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn double_tap_on_a_buried_anchor_keeps_editing_it_in_place() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let (anchor, html) = bot.active();
    let tasks = buttons(&html)
        .into_iter()
        .find(|(label, _)| label.contains("Задачи"))
        .expect("tasks button")
        .1;

    deliver_message(&mut bot, "<p>напоминание</p>").await;
    let buried: bool = sqlx::query_scalar("SELECT buried FROM telegram_views WHERE chat_id = $1")
        .bind(bot.chat)
        .fetch_one(&db.pool)
        .await
        .expect("view");
    assert!(buried, "a notification must bury the anchor");
    bot.fake.clear_calls();

    bot.press_data(&tasks, anchor).await;
    bot.press_data(&tasks, anchor).await;

    let calls = bot.fake.calls();
    let edits = calls
        .iter()
        .filter(|call| matches!(call, Call::EditRich { id, .. } if *id == anchor))
        .count();
    assert_eq!(
        edits, 2,
        "a repeated tap on the anchor must edit it in place: {calls:?}"
    );
    assert!(
        !has_send(&calls),
        "a repeated tap must not send a new screen: {calls:?}"
    );
    assert!(
        !calls.iter().any(|call| matches!(call, Call::Delete { .. })),
        "a repeated tap must not delete the anchor: {calls:?}"
    );
    assert_eq!(bot.active().0, anchor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn back_from_card_returns_to_the_same_list_page_in_the_same_message() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    for n in 0..9 {
        bot.text(&format!("Задача {n}")).await;
        bot.press("Сохранить").await;
    }
    bot.press("Назад").await;
    bot.fake.clear_calls();

    bot.press("Задачи").await;
    bot.press("→").await;
    bot.assert_screen_contains("Страница 2 из 2");
    let (anchor, _) = bot.active();

    let task = buttons(&bot.screen())
        .into_iter()
        .map(|(label, _)| label)
        .find(|label| label.starts_with("Задача "))
        .expect("a task on the second page");
    bot.press(&task).await;
    bot.assert_screen_contains(&format!("Задачи › {task}"));

    bot.press("Назад").await;
    bot.assert_screen_contains("Страница 2 из 2");
    assert_eq!(
        bot.active().0,
        anchor,
        "the same screen message must be edited"
    );
    assert!(bot.fake.sent().is_empty(), "{:?}", bot.fake.sent());
    // В чате носитель клавиатуры и активный экран.
    assert_eq!(bot.fake.messages(bot.chat).len(), 2);
}

// 0009-events 8.4: свободный текст на повестке уходит в общий разбор.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_on_the_agenda_screen_starts_the_general_capture() {
    let db = db().await;
    let id = next_telegram_id();
    let handler = Bot::new("tasklerqbot")
        .with_llm(support::llm::capture_handle())
        .with_tenancy(tasklerq::config::TenancyMode::Multi);
    let mut bot = Harness::with_handler(&db.pool, id, Arc::new(handler), FakeTelegram::new());
    bot.text("/start").await;
    bot.text("Семья").await;
    bot.press("Москва").await;
    bot.press("меню").await;

    bot.press("Повестка").await;
    bot.assert_screen_contains("Напишите задачу или покупку — я разберу.");

    bot.text("купить молоко").await;
    bot.assert_screen_contains("Разбираю сообщение");
}

// 0009-events 9.1: «➕ Событие» в повестке открывает редактор события.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agenda_creates_an_event_with_an_interval() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.press("Повестка").await;
    bot.assert_has_button("➕ Событие");
    bot.press("Событие").await;
    bot.assert_screen_contains("Как назвать событие?");
    bot.assert_screen_contains("Список: Календарь");
    bot.text("Маникюр").await;
    bot.assert_screen_contains("Название: Маникюр");
    for absent in ["Приоритет", "Подзадачи", "Количество", "Единица"]
    {
        assert!(
            bot.find_button(absent).is_none(),
            "an event editor must not have the `{absent}` field:\n{}",
            bot.screen()
        );
    }

    bot.press("Начало").await;
    bot.assert_screen_contains("Когда начало?");
    bot.assert_has_button("Дата и время");
    assert!(
        bot.find_button("Без срока").is_none(),
        "an event must always have a start:\n{}",
        bot.screen()
    );
    bot.press("Дата и время").await;
    bot.text("завтра 14:00").await;
    bot.assert_screen_contains("Начало: Завтра, 14:00");

    bot.press("Конец").await;
    bot.assert_screen_contains("Когда конец?");
    bot.press("Дата и время").await;
    bot.text("15:30").await;
    bot.assert_screen_contains("Конец: Завтра, 15:30");

    bot.press("Сохранить").await;
    bot.assert_screen_contains("Добавлено");
    // После сохранения бот возвращает в повестку, где видно новое событие.
    bot.assert_has_button("➕ Событие");
    bot.assert_screen_contains("14:00–15:30 Маникюр");

    let household = test_household(&db.pool, bot.chat).await;
    let (kind, due_at, end_at): (String, chrono::DateTime<Utc>, chrono::DateTime<Utc>) =
        sqlx::query_as(
            "SELECT l.kind::text, i.due_at, i.end_at
             FROM items i JOIN lists l ON l.id = i.list_id
             WHERE i.household_id = $1 AND i.title = 'Маникюр' AND i.deleted_at IS NULL",
        )
        .bind(household.household_id)
        .fetch_one(&db.pool)
        .await
        .expect("event");
    assert_eq!(kind, "events");
    let local_start = due_at.with_timezone(&moscow());
    let tomorrow = bot.now.with_timezone(&moscow()).date_naive() + Duration::days(1);
    assert_eq!(local_start.date_naive(), tomorrow);
    assert_eq!(local_start.format("%H:%M").to_string(), "14:00");
    assert_eq!(end_at - due_at, Duration::minutes(90));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_editor_end_without_a_date_stays_on_the_start_day() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.press("Повестка").await;
    bot.press("Событие").await;
    bot.text("Маникюр").await;
    bot.press("Начало").await;
    bot.press("Дата и время").await;
    bot.text("завтра 14:00").await;
    bot.press("Конец").await;
    bot.press("Дата и время").await;
    bot.text("15:30").await;
    bot.press("Сохранить").await;

    let household = test_household(&db.pool, bot.chat).await;
    let (due_at, end_at): (chrono::DateTime<Utc>, chrono::DateTime<Utc>) = sqlx::query_as(
        "SELECT due_at, end_at FROM items
         WHERE household_id = $1 AND title = 'Маникюр' AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("event");
    let start = due_at.with_timezone(&moscow());
    let end = end_at.with_timezone(&moscow());
    assert_eq!(
        end.date_naive(),
        start.date_naive(),
        "a time-only end belongs to the start day"
    );
    assert_eq!(end.format("%H:%M").to_string(), "15:30");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_editor_end_without_a_date_after_midnight_moves_to_the_next_day() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.press("Повестка").await;
    bot.press("Событие").await;
    bot.text("Ночная смена").await;
    bot.press("Начало").await;
    bot.press("Дата и время").await;
    bot.text("завтра 23:00").await;
    bot.press("Конец").await;
    bot.press("Дата и время").await;
    bot.text("01:00").await;
    bot.press("Сохранить").await;

    let household = test_household(&db.pool, bot.chat).await;
    let (due_at, end_at): (chrono::DateTime<Utc>, chrono::DateTime<Utc>) = sqlx::query_as(
        "SELECT due_at, end_at FROM items
         WHERE household_id = $1 AND title = 'Ночная смена' AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("event");
    let start = due_at.with_timezone(&moscow());
    let end = end_at.with_timezone(&moscow());
    assert_eq!(
        end.date_naive(),
        start.date_naive() + Duration::days(1),
        "an end not later than the start belongs to the next day"
    );
    assert_eq!(end.format("%H:%M").to_string(), "01:00");
}

// 0009-events 9.1: список события выбирается только среди списков событий.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_editor_list_choice_offers_only_event_lists() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = test_household(&db.pool, bot.chat).await;
    let mut conn = db.pool.acquire().await.expect("connection");
    tasklerq::storage::repositories::lists::create(
        &mut conn,
        household.household_id,
        ListKind::Events,
        "Школа",
        Utc::now(),
    )
    .await
    .expect("school list");
    drop(conn);

    bot.press("Повестка").await;
    bot.press("Событие").await;
    bot.text("Маникюр").await;
    bot.press("Список").await;
    let labels: Vec<String> = bot.buttons().into_iter().map(|(label, _)| label).collect();
    assert!(
        labels.iter().any(|label| label.contains("Календарь"))
            && labels.iter().any(|label| label.contains("Школа")),
        "event lists must be offered: {labels:?}"
    );
    assert!(
        labels
            .iter()
            .all(|label| !label.contains("Задачи") && !label.contains("Покупки")),
        "a task or purchase list must not be offered for an event: {labels:?}"
    );
}

// 0009-events 9.1: «Без конца» у существующего события очищает конец.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_editor_clears_an_existing_end() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = test_household(&db.pool, bot.chat).await;
    let tz = moscow();
    let tomorrow = (bot.now + Duration::days(1))
        .with_timezone(&tz)
        .date_naive();
    let start = tz
        .with_ymd_and_hms(tomorrow.year(), tomorrow.month(), tomorrow.day(), 14, 0, 0)
        .single()
        .expect("local start")
        .with_timezone(&Utc);
    let mut event = new_item(household.events_list_id, "Маникюр");
    event.due_at = Some(start);
    event.end_at = Some(start + Duration::hours(1));
    create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        event,
    )
    .await;

    bot.press("Повестка").await;
    bot.press("Маникюр").await;
    bot.press("Править").await;
    bot.press("Конец").await;
    bot.press("Без конца").await;
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Сохранено");

    let (end_at, end_date): (Option<chrono::DateTime<Utc>>, Option<NaiveDate>) = sqlx::query_as(
        "SELECT end_at, end_date FROM items
         WHERE household_id = $1 AND title = 'Маникюр' AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("event");
    assert_eq!((end_at, end_date), (None, None));
}

// 0009-events 9.1: при правке события конец раньше начала объясняется.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_editor_rejects_an_end_before_the_start_while_editing() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = test_household(&db.pool, bot.chat).await;
    let tz = moscow();
    let tomorrow = (bot.now + Duration::days(1))
        .with_timezone(&tz)
        .date_naive();
    let start = tz
        .with_ymd_and_hms(tomorrow.year(), tomorrow.month(), tomorrow.day(), 14, 0, 0)
        .single()
        .expect("local start")
        .with_timezone(&Utc);
    let end = start + Duration::hours(1);
    let mut event = new_item(household.events_list_id, "Маникюр");
    event.due_at = Some(start);
    event.end_at = Some(end);
    create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        event,
    )
    .await;

    bot.press("Повестка").await;
    bot.press("Маникюр").await;
    bot.press("Править").await;
    bot.press("Конец").await;
    bot.press("Дата и время").await;
    bot.text("сегодня 09:00").await;
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Конец раньше начала.");
    bot.assert_has_button("💾 Сохранить");

    let saved: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
        "SELECT end_at FROM items
         WHERE household_id = $1 AND title = 'Маникюр' AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("event");
    assert_eq!(
        saved,
        Some(end),
        "a rejected edit must not change the event"
    );
}

// 0009-events 9.1: время без даты после уже заданной даты снова считается от
// дня начала.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_editor_repeated_time_only_end_uses_the_start_day() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.press("Повестка").await;
    bot.press("Событие").await;
    bot.text("Маникюр").await;
    bot.press("Начало").await;
    bot.press("Дата и время").await;
    bot.text("завтра 14:00").await;
    bot.press("Конец").await;
    bot.press("Дата и время").await;
    bot.text("послезавтра 10:00").await;
    bot.assert_screen_contains("Конец: Послезавтра, 10:00");
    bot.press("Конец").await;
    bot.press("Дата и время").await;
    bot.text("15:30").await;
    bot.assert_screen_contains("Конец: Завтра, 15:30");
    bot.press("Сохранить").await;

    let household = test_household(&db.pool, bot.chat).await;
    let (due_at, end_at): (chrono::DateTime<Utc>, chrono::DateTime<Utc>) = sqlx::query_as(
        "SELECT due_at, end_at FROM items
         WHERE household_id = $1 AND title = 'Маникюр' AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("event");
    assert_eq!(
        end_at.with_timezone(&moscow()).date_naive(),
        due_at.with_timezone(&moscow()).date_naive()
    );
    assert_eq!(end_at - due_at, Duration::minutes(90));
}

// 0009-events 9.1: конец того же вида, что начало.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_editor_rejects_a_time_only_end_for_an_all_day_event() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.press("Повестка").await;
    bot.press("Событие").await;
    bot.text("Отпуск").await;
    bot.press("Начало").await;
    bot.press("Завтра").await;
    bot.press("Конец").await;
    bot.press("Дата и время").await;
    bot.text("15:30").await;
    bot.press("Сохранить").await;
    bot.assert_screen_contains("У события без времени конец задаётся датой.");

    let household = test_household(&db.pool, bot.chat).await;
    let saved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items
         WHERE household_id = $1 AND title = 'Отпуск' AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("count");
    assert_eq!(saved, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_editor_rejects_a_date_only_end_for_a_timed_event() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;

    bot.press("Повестка").await;
    bot.press("Событие").await;
    bot.text("Маникюр").await;
    bot.press("Начало").await;
    bot.press("Дата и время").await;
    bot.text("завтра 14:00").await;
    bot.press("Конец").await;
    bot.press("Дата и время").await;
    bot.text("послезавтра").await;
    bot.press("Сохранить").await;
    bot.assert_screen_contains("Для события со временем укажите время конца.");

    let household = test_household(&db.pool, bot.chat).await;
    let saved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items
         WHERE household_id = $1 AND title = 'Маникюр' AND deleted_at IS NULL",
    )
    .bind(household.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("count");
    assert_eq!(saved, 0);
}

// 0009-events 9.2 (ревью 9.1): открытый и закрытый шаг «Конец» с прежним
// значением не блокирует перенос начала — конец сдвигает домен.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_editor_confirmed_end_does_not_block_a_later_start() {
    let db = db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = test_household(&db.pool, bot.chat).await;
    let tz = moscow();
    let tomorrow = (bot.now + Duration::days(1))
        .with_timezone(&tz)
        .date_naive();
    let at = |hour: u32| {
        tz.with_ymd_and_hms(
            tomorrow.year(),
            tomorrow.month(),
            tomorrow.day(),
            hour,
            0,
            0,
        )
        .single()
        .expect("local time")
        .with_timezone(&Utc)
    };
    let mut event = new_item(household.events_list_id, "Маникюр");
    event.due_at = Some(at(14));
    event.end_at = Some(at(15));
    let event = create_item(
        &db.pool,
        &household,
        household.events_list_id,
        &household.owner(),
        event,
    )
    .await;

    bot.press("Повестка").await;
    bot.press("Маникюр").await;
    bot.press("Править").await;
    bot.press("Начало").await;
    bot.press("Дата и время").await;
    bot.text("завтра 16:00").await;
    bot.press("Конец").await;
    bot.press("Дата и время").await;
    bot.text("завтра 15:00").await;
    bot.press("Сохранить").await;

    bot.assert_screen_contains("Сохранено");
    let (due_at, end_at): (Option<chrono::DateTime<Utc>>, Option<chrono::DateTime<Utc>>) =
        sqlx::query_as("SELECT due_at, end_at FROM items WHERE id = $1")
            .bind(event.id)
            .fetch_one(&db.pool)
            .await
            .expect("event");
    assert_eq!(
        (due_at, end_at),
        (Some(at(16)), Some(at(17))),
        "the end follows the moved start and keeps the one-hour duration"
    );
}

// ---- `/admin`: восстановление доступа через бота -------------------------

/// Учётная запись администратора с привязкой и (необязательным) origin.
async fn admin_account(
    pool: &sqlx::PgPool,
    telegram_user_id: Option<i64>,
    console_origin: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO admin_accounts
             (id, username, password_hash, telegram_user_id, telegram_name, console_origin)
         VALUES ($1, 'admin', 'test-hash', $2, $3, $4)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(telegram_user_id)
    .bind(telegram_user_id.map(|_| "Alice"))
    .bind(console_origin)
    .execute(pool)
    .await
    .expect("administrator account");
}

/// Живое сообщение со ссылкой восстановления.
fn recovery_message(bot: &Harness) -> (i64, String) {
    bot.fake
        .messages(bot.chat)
        .into_iter()
        .rev()
        .find(|(_, html)| html.contains("/admin/recover/"))
        .unwrap_or_else(|| {
            panic!(
                "no recovery link in the chat: {:?}",
                bot.fake.messages(bot.chat)
            )
        })
}

/// HTML без значений callback-токенов: каждый рендер выдаёт новые, а текст и
/// кнопки ответа должны совпадать.
fn without_callback_tokens(html: &str) -> String {
    let marker = "data=\"t:";
    let mut result = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find(marker) {
        let (before, after) = rest.split_at(start + marker.len());
        result.push_str(before);
        rest = &after[16.min(after.len())..];
    }
    result.push_str(rest);
    result
}

/// Код из ссылки `<origin>/admin/recover/<код>`.
fn recovery_code(html: &str) -> String {
    let marker = "/admin/recover/";
    let start = html
        .find(marker)
        .unwrap_or_else(|| panic!("no recovery link in:\n{html}"))
        + marker.len();
    html[start..].chars().take(22).collect()
}

async fn active_recovery(pool: &sqlx::PgPool, code: &str, now: chrono::DateTime<Utc>) -> bool {
    let mut conn = pool.acquire().await.expect("connection");
    tasklerq::admin_console::codes::find_active(
        &mut conn,
        tasklerq::admin_console::codes::Purpose::Recovery,
        code,
        now,
    )
    .await
    .expect("find the recovery code")
    .is_some()
}

async fn recovery_code_count(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM admin_one_time_codes WHERE purpose = 'recovery'")
        .fetch_one(pool)
        .await
        .expect("recovery codes")
}

async fn recovery_audit(pool: &sqlx::PgPool) -> Vec<serde_json::Value> {
    sqlx::query_scalar(
        "SELECT payload FROM audit_events WHERE event_type::text = 'admin_recovery_issued'",
    )
    .fetch_all(pool)
    .await
    .expect("recovery audit")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_sends_a_hidden_expiring_recovery_link_to_the_linked_account() {
    let db = isolated_db().await;
    let mut bot = Harness::new(&db.pool, next_telegram_id());
    admin_account(&db.pool, Some(bot.chat), Some("http://nas:18081")).await;

    // Прежний код recovery должен погаснуть при выпуске нового.
    let previous = tasklerq::admin_console::codes::issue(
        &db.pool,
        tasklerq::admin_console::codes::Purpose::Recovery,
        None,
        bot.now,
    )
    .await
    .expect("a previous recovery code");

    bot.text("/admin").await;

    let (message_id, html) = recovery_message(&bot);
    assert!(
        html.contains("http://nas:18081/admin/recover/"),
        "the link points at the console origin:\n{html}"
    );

    // Предпросмотр отключён в самом запросе Bot API.
    let send = bot
        .fake
        .calls()
        .into_iter()
        .find_map(|call| match call {
            Call::Send {
                id,
                disable_preview,
                ..
            } if id == message_id => Some(disable_preview),
            _ => None,
        })
        .expect("the link is sent as a plain message");
    assert!(send, "the link preview must be disabled");

    // Новый код действует, срок — как у recovery из 0013; прежний погашен.
    let code = recovery_code(&html);
    assert!(active_recovery(&db.pool, &code, bot.now).await);
    assert!(
        !active_recovery(&db.pool, &previous.code, bot.now).await,
        "issuing a new link must consume the previous code"
    );
    let lifetime: f64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM (expires_at - created_at))::float8
         FROM admin_one_time_codes WHERE purpose = 'recovery' AND used_at IS NULL",
    )
    .fetch_one(&db.pool)
    .await
    .expect("the active recovery code");
    assert!(
        (lifetime - 900.0).abs() < 1.0,
        "the recovery code lives fifteen minutes: {lifetime}"
    );

    // Аудит: один выпуск, без кода и ссылки; форма payload как у CLI.
    let audit = recovery_audit(&db.pool).await;
    assert_eq!(audit.len(), 1);
    assert_eq!(
        audit[0],
        json!({ "suppressed": 0 }),
        "the bot must write the same payload as `tasklerq admin reset-password`"
    );
    assert!(
        !audit[0].to_string().contains(&code),
        "the audit must not contain the code: {:?}",
        audit[0]
    );

    // Сообщение удаляется через 15 минут после доставки.
    let (sent_at, delete_at): (chrono::DateTime<Utc>, chrono::DateTime<Utc>) = sqlx::query_as(
        "SELECT m.sent_at, d.next_attempt_at
           FROM outbox m
           JOIN outbox d ON d.chat_id = m.chat_id AND d.kind = 'delete'
                        AND (d.payload->>'message_id')::bigint = m.message_id
          WHERE m.chat_id = $1 AND m.kind = 'message' AND m.message_id = $2",
    )
    .bind(bot.chat)
    .bind(message_id)
    .fetch_one(&db.pool)
    .await
    .expect("the scheduled delete");
    assert!(
        (delete_at - sent_at - Duration::seconds(900))
            .num_milliseconds()
            .abs()
            < 1_000,
        "the message must be deleted fifteen minutes after delivery"
    );

    bot.advance(Duration::minutes(15));
    bot.deliver().await;
    assert!(
        !is_alive(&bot, message_id),
        "the message with the link must be deleted by its timer"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_without_a_console_origin_hints_at_the_cli_and_issues_nothing() {
    let db = isolated_db().await;
    let mut bot = Harness::new(&db.pool, next_telegram_id());
    admin_account(&db.pool, Some(bot.chat), None).await;

    bot.text("/admin").await;
    bot.assert_latest_contains("tasklerq admin reset-password");
    assert_eq!(recovery_code_count(&db.pool).await, 0);
    assert!(recovery_audit(&db.pool).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_requests_without_a_console_origin_do_not_spend_the_limit() {
    let db = isolated_db().await;
    let mut bot = Harness::new(&db.pool, next_telegram_id());
    admin_account(&db.pool, Some(bot.chat), None).await;

    for _ in 0..3 {
        bot.text("/admin").await;
        bot.assert_latest_contains("tasklerq admin reset-password");
    }
    assert_eq!(recovery_code_count(&db.pool).await, 0);
    assert!(recovery_audit(&db.pool).await.is_empty());

    // Адрес консоли появился после входа администратора: лимит не израсходован.
    sqlx::query("UPDATE admin_accounts SET console_origin = 'http://nas:18081'")
        .execute(&db.pool)
        .await
        .expect("console origin");

    bot.text("/admin").await;
    assert!(
        recovery_message(&bot)
            .1
            .contains("http://nas:18081/admin/recover/"),
        "the first request after the origin is known must pass"
    );
    assert_eq!(recovery_code_count(&db.pool).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_from_a_stranger_is_the_unknown_command() {
    let db = isolated_db().await;
    let admin_id = next_telegram_id();
    admin_account(&db.pool, Some(admin_id), Some("http://nas:18081")).await;

    // Не участник household.
    let mut stranger = Harness::new(&db.pool, next_telegram_id());
    stranger.text("/nosuchcommand").await;
    let unknown = stranger.latest().1;
    stranger.text("/admin").await;
    assert_eq!(
        stranger.latest().1,
        unknown,
        "`/admin` from an unlinked account must answer byte for byte like an unknown command"
    );

    // Участник household, не привязанный к администратору.
    let mut member = onboarded(&db.pool).await;
    member.text("/nosuchcommand").await;
    let unknown = without_callback_tokens(&member.latest().1);
    member.text("/admin").await;
    assert_eq!(
        without_callback_tokens(&member.latest().1),
        unknown,
        "a household member without a Telegram link must see the unknown command"
    );

    assert_eq!(recovery_code_count(&db.pool).await, 0);
    assert!(recovery_audit(&db.pool).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_from_a_pending_candidate_is_the_unknown_command() {
    let db = isolated_db().await;
    let bot_id = next_telegram_id();
    admin_account(&db.pool, None, Some("http://nas:18081")).await;
    sqlx::query(
        "UPDATE admin_accounts SET pending_telegram_user_id = $1, pending_telegram_name = 'Alice'",
    )
    .bind(bot_id)
    .execute(&db.pool)
    .await
    .expect("candidate");

    let mut bot = Harness::new(&db.pool, bot_id);
    bot.text("/admin").await;
    bot.assert_latest_contains("Не знаю такой команды");
    assert_eq!(recovery_code_count(&db.pool).await, 0);
    assert!(recovery_audit(&db.pool).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fourth_admin_request_within_an_hour_is_refused() {
    let db = isolated_db().await;
    let mut bot = Harness::new(&db.pool, next_telegram_id());
    admin_account(&db.pool, Some(bot.chat), Some("http://nas:18081")).await;

    for _ in 0..3 {
        bot.text("/admin").await;
        assert!(recovery_message(&bot).1.contains("/admin/recover/"));
    }
    assert_eq!(recovery_code_count(&db.pool).await, 3);

    bot.text("/admin").await;
    bot.assert_latest_contains("Слишком часто");
    assert_eq!(
        recovery_code_count(&db.pool).await,
        3,
        "the refused request must not issue a fourth code"
    );
    let limited: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT payload FROM audit_events WHERE event_type::text = 'rate_limited'",
    )
    .fetch_all(&db.pool)
    .await
    .expect("rate limit audit");
    assert_eq!(limited.len(), 1);
    assert_eq!(
        limited[0]["limit"],
        serde_json::json!("admin_telegram_recovery_per_hour")
    );

    // Час прошёл: окно лимита освободилось.
    bot.advance(Duration::hours(1));
    bot.text("/admin").await;
    assert!(
        recovery_message(&bot).1.contains("/admin/recover/"),
        "the limit must reset after an hour"
    );
    assert_eq!(
        recovery_code_count(&db.pool).await,
        4,
        "the request after the window issues a new code"
    );
}
