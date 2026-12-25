//! Сценарии разбора текста через LLM в Telegram: очередь, карточка черновика,
//! правка, сохранение и отмена.

use crate::support;

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use tasklerq::config::DEFAULT_DAILY_QUOTA;
use tasklerq::llm::{Chain, LlmError, LlmHandle, LlmSnapshot};
use tasklerq::security_audit::Audit;
use tasklerq::telegram::bot::Bot;
use tasklerq::telegram::capture_worker::{CaptureWorker, MAX_ATTEMPTS, Pass};
use tasklerq::telegram::ru;
use tokio::sync::Notify;

use support::telegram::{Call, FakeTelegram, Harness, button_rows};
use support::{db, next_telegram_id};

/// Двойник слота: отдаёт заготовленные ответы по очереди.
type StubAi = support::llm::BackendDouble;

fn validation_failures() -> f64 {
    tasklerq::metrics::render()
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(' ')?;
            (name == "llm_validation_failures_total")
                .then(|| value.parse::<f64>().ok())
                .flatten()
        })
        .unwrap_or(0.0)
}

fn date_in_days(days: i64) -> String {
    (Utc::now() + Duration::days(days))
        .format("%Y-%m-%d")
        .to_string()
}

/// Ответ LLM: задача со сроком и покупка.
fn two_items() -> Value {
    json!({"items": [
        support::llm::v4::with(support::llm::v4::with(support::llm::v4::task("Позвонить маме"), "date", support::llm::v4::date_ymd(&date_in_days(2))), "time", json!("18:00")),
        support::llm::v4::with(support::llm::v4::with(support::llm::v4::shopping("Молоко"), "quantity", json!(2)), "unit", json!("л"))
    ]})
}

/// Ответ LLM: больше 20 элементов, пользователя просят разделить текст.
fn too_many_items() -> Value {
    let items: Vec<Value> = (0..21)
        .map(|n| json!(support::llm::v4::task(&format!("Дело {n}"))))
        .collect();
    json!({"items": items})
}

struct Stand {
    bot: Harness,
    worker: CaptureWorker,
    ai: Arc<StubAi>,
    chain: Arc<Chain>,
    llm: LlmHandle,
}

/// Сколько разборов в минуту допускает бот.
const PARSES_PER_MINUTE: i64 = 10;

async fn stand(pool: &PgPool, answers: Vec<Result<Value, LlmError>>) -> Stand {
    stand_with(pool, answers, DEFAULT_DAILY_QUOTA, true).await
}

async fn stand_with(
    pool: &PgPool,
    answers: Vec<Result<Value, LlmError>>,
    quota: u32,
    llm_capture: bool,
) -> Stand {
    stand_full(pool, answers, quota, llm_capture).await
}

async fn stand_full(
    pool: &PgPool,
    answers: Vec<Result<Value, LlmError>>,
    quota: u32,
    llm_capture: bool,
) -> Stand {
    let ai = StubAi::new(answers);
    let chain = Arc::new(support::llm::chain(ai.clone(), None));
    stand_with_chain(pool, ai, chain, quota, llm_capture).await
}

async fn stand_with_chain(
    pool: &PgPool,
    ai: Arc<StubAi>,
    chain: Arc<Chain>,
    quota: u32,
    llm_capture: bool,
) -> Stand {
    let id = next_telegram_id();
    let llm = LlmHandle::new(LlmSnapshot::for_tests_without_settings(
        Some(chain.clone()),
        quota,
    ));
    let handler = Bot::new("tasklerqbot")
        .with_llm(if llm_capture {
            llm.clone()
        } else {
            LlmHandle::empty()
        })
        .with_tenancy(tasklerq::config::TenancyMode::Multi);
    let mut bot = Harness::with_handler(pool, id, Arc::new(handler.clone()), FakeTelegram::new());
    bot.text("/start").await;
    bot.text("Семья").await;
    bot.press("Москва").await;
    bot.press("меню").await;

    let worker = CaptureWorker::new(
        pool.clone(),
        llm.clone(),
        handler,
        Arc::new(Notify::new()),
        Audit::new(pool.clone()),
    )
    .only_chat(id);
    Stand {
        bot,
        worker,
        ai,
        chain,
        llm,
    }
}

async fn stand_with_quota(
    pool: &PgPool,
    answers: Vec<Result<Value, LlmError>>,
    quota: u32,
) -> Stand {
    stand_with(pool, answers, quota, true).await
}

impl Stand {
    /// Задания этого чата: очередь общая, соседние тесты ставят свои.
    async fn jobs(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM capture_jobs WHERE chat_id = $1")
            .bind(self.bot.chat)
            .fetch_one(&self.bot.pool)
            .await
            .expect("count jobs")
    }

    /// Последний `seq` outbox этого чата.
    async fn last_outbox_seq(&self) -> i64 {
        sqlx::query_scalar("SELECT coalesce(max(seq), 0) FROM outbox WHERE chat_id = $1")
            .bind(self.bot.chat)
            .fetch_one(&self.bot.pool)
            .await
            .expect("max outbox seq")
    }

    /// Строки outbox, появившиеся после `seq`: `(вид, message_id)`.
    async fn outbox_since(&self, seq: i64) -> Vec<(String, Option<i64>)> {
        sqlx::query_as(
            "SELECT kind::text AS kind, (payload->>'message_id')::bigint AS message_id
             FROM outbox
             WHERE chat_id = $1 AND seq > $2
             ORDER BY seq",
        )
        .bind(self.bot.chat)
        .bind(seq)
        .fetch_all(&self.bot.pool)
        .await
        .expect("outbox rows")
    }

    async fn household_items(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM items i JOIN users u ON u.household_id = i.household_id
             WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL",
        )
        .bind(self.bot.chat)
        .fetch_one(&self.bot.pool)
        .await
        .expect("count")
    }

    /// Один проход воркера и доставка результата.
    async fn work(&mut self) -> Pass {
        let pass = self
            .worker
            .run_once(self.bot.now)
            .await
            .expect("worker pass");
        self.bot.deliver().await;
        pass
    }

    /// Отправить текст и довести его до карточки.
    async fn capture(&mut self, text: &str) {
        self.bot.text(text).await;
        assert_eq!(self.work().await, Pass::Drafted);
    }

    /// Состояние активного экрана чата.
    async fn view_state(&self) -> String {
        sqlx::query_scalar("SELECT state::text FROM telegram_views WHERE chat_id = $1")
            .bind(self.bot.chat)
            .fetch_one(&self.bot.pool)
            .await
            .expect("view state")
    }
}

async fn household_id(pool: &PgPool, chat: i64) -> uuid::Uuid {
    sqlx::query_scalar("SELECT household_id FROM users WHERE telegram_user_id = $1")
        .bind(chat)
        .fetch_one(pool)
        .await
        .expect("household")
}

async fn rename_member(pool: &PgPool, chat: i64, name: &str, username: &str) {
    sqlx::query("UPDATE users SET display_name = $2, username = $3 WHERE telegram_user_id = $1")
        .bind(chat)
        .bind(name)
        .bind(username)
        .execute(pool)
        .await
        .expect("rename");
}

async fn add_member(
    pool: &PgPool,
    household_id: uuid::Uuid,
    name: &str,
    username: &str,
) -> uuid::Uuid {
    let id = uuid::Uuid::now_v7();
    let telegram_id = support::next_telegram_id();
    sqlx::query(
        "INSERT INTO users (
             id, household_id, telegram_user_id, telegram_chat_id, display_name,
             username, role, settings, created_at, updated_at
         )
         VALUES ($1, $2, $3, $3, $4, $5, 'member', '{}'::jsonb, now(), now())",
    )
    .bind(id)
    .bind(household_id)
    .bind(telegram_id)
    .bind(name)
    .bind(username)
    .execute(pool)
    .await
    .expect("member");
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_is_queued_and_the_card_replaces_the_waiting_screen() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    stand.bot.fake.clear_calls();

    stand
        .bot
        .text("завтра в 18:00 позвонить маме, купить молоко")
        .await;
    stand.bot.assert_screen_contains("Разбираю сообщение");
    assert_eq!(stand.ai.calls(), 0, "the bot must not wait for the LLM");
    assert_eq!(stand.jobs().await, 1);
    assert_eq!(stand.household_items().await, 0);

    assert_eq!(stand.work().await, Pass::Drafted);

    stand.bot.assert_screen_contains("Разобрал: 2 позиции");
    stand.bot.assert_screen_contains("Позвонить маме");
    stand.bot.assert_screen_contains("Молоко");
    stand.bot.assert_screen_contains("Количество: 2 л");
    stand.bot.assert_has_button("Сохранить всё");
    stand.bot.assert_has_button("Изменить 1");
    stand.bot.assert_has_button("Удалить 2");
    stand.bot.assert_has_button("Отмена");
    // Ожидание заменено карточкой в том же сообщении; в чате ещё носитель.
    assert_eq!(stand.bot.fake.messages(stand.bot.chat).len(), 2);
    assert_eq!(
        stand.household_items().await,
        0,
        "nothing before confirming"
    );

    let requests = stand.ai.requests();
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|message| message.content.contains("позвонить маме")),
        "the user text must reach the LLM as data"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_from_the_parse_is_saved_by_save_all() {
    let db = db().await;
    let answer = json!({"items": [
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
        support::llm::v4::shopping("Молоко")
    ]});
    let mut stand = stand(&db.pool, vec![Ok(answer)]).await;
    stand
        .bot
        .set_now("2026-11-10T09:00:00Z".parse().expect("time"));

    stand
        .capture("маникюр завтра с 14 до 15:30, купить молоко")
        .await;

    // Событие показывается интервалом, а не обычным сроком.
    stand.bot.assert_screen_contains("Маникюр");
    stand.bot.assert_screen_contains("Список: Календарь");
    stand.bot.assert_screen_contains("14:00–15:30");
    assert!(
        !stand.bot.screen().contains("Срок:"),
        "an event must not be shown as a plain due:\n{}",
        stand.bot.screen()
    );
    stand.bot.assert_screen_contains("Молоко");
    stand.bot.assert_has_button("Сохранить всё");
    assert_eq!(stand.household_items().await, 0);
    assert_eq!(stand.ai.calls(), 1, "the parse must call the LLM once");

    stand.bot.press("Сохранить всё").await;

    let household = household_id(&db.pool, stand.bot.chat).await;
    let (list_kind, due_at, end_at): (String, Option<DateTime<Utc>>, Option<DateTime<Utc>>) =
        sqlx::query_as(
            "SELECT l.kind::text, i.due_at, i.end_at
             FROM items i JOIN lists l ON l.id = i.list_id
             WHERE i.household_id = $1 AND i.title = 'Маникюр'",
        )
        .bind(household)
        .fetch_one(&db.pool)
        .await
        .expect("saved event");
    assert_eq!(list_kind, "events");
    let start = due_at
        .expect("the event has a start")
        .with_timezone(&chrono_tz::Europe::Moscow);
    assert_eq!(start.date_naive().to_string(), "2026-11-11");
    assert_eq!(start.format("%H:%M").to_string(), "14:00");
    let end = end_at
        .expect("saving must keep the event end")
        .with_timezone(&chrono_tz::Europe::Moscow);
    assert_eq!(end.date_naive().to_string(), "2026-11-11");
    assert_eq!(end.format("%H:%M").to_string(), "15:30");

    let milk: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items i JOIN lists l ON l.id = i.list_id
         WHERE i.household_id = $1 AND i.title = 'Молоко' AND l.kind = 'shopping'",
    )
    .bind(household)
    .fetch_one(&db.pool)
    .await
    .expect("saved purchase");
    assert_eq!(
        milk, 1,
        "the draft saves the event and the purchase together"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_event_editor_changes_the_draft_end_without_calling_the_llm() {
    let db = db().await;
    let answer = json!({"items": [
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
        )
    ]});
    let mut stand = stand(&db.pool, vec![Ok(answer)]).await;
    stand
        .bot
        .set_now("2026-11-10T09:00:00Z".parse().expect("time"));

    stand.capture("маникюр завтра с 14 до 15:30").await;
    assert_eq!(stand.ai.calls(), 1);

    // «Изменить» у события открывает редактор события, а не отказывает.
    stand.bot.press("Изменить 1").await;
    stand.bot.assert_screen_contains("Начало: Завтра, 14:00");
    stand.bot.assert_screen_contains("Конец: Завтра, 15:30");
    stand.bot.assert_has_button("🏁 Конец");
    stand.bot.assert_has_button("🔁 Повторение");

    stand.bot.press("🏁 Конец").await;
    stand.bot.press("Дата и время").await;
    stand.bot.text("16:00").await;

    stand.bot.assert_screen_contains("Конец: Завтра, 16:00");
    stand.bot.press("Сохранить").await;

    // Сохранение правки возвращает к черновику без вызова LLM.
    stand.bot.assert_screen_contains("Маникюр");
    stand.bot.assert_screen_contains("14:00–16:00");
    assert_eq!(
        stand.ai.calls(),
        1,
        "editing a draft item must not call the LLM"
    );

    stand.bot.press("Сохранить всё").await;

    let household = household_id(&db.pool, stand.bot.chat).await;
    let end_at: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT end_at FROM items
         WHERE household_id = $1 AND title = 'Маникюр'",
    )
    .bind(household)
    .fetch_one(&db.pool)
    .await
    .expect("saved event");
    let end = end_at
        .expect("the event keeps the edited end")
        .with_timezone(&chrono_tz::Europe::Moscow);
    assert_eq!(end.date_naive().to_string(), "2026-11-11");
    assert_eq!(end.format("%H:%M").to_string(), "16:00");
    assert_eq!(stand.ai.calls(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_all_day_event_with_an_end_time_from_the_llm_saves_without_changes() {
    let db = db().await;
    // Модель назвала время конца вседневного события, а дату конца — нет:
    // валидатор время отбрасывает, и форма не должна получить «конец без
    // времени начала».
    let answer = json!({"items": [
        support::llm::v4::with(
            support::llm::v4::with(
                support::llm::v4::event("Маникюр"),
                "date",
                support::llm::v4::date_offset(1, "days"),
            ),
            "end_time",
            json!("15:30"),
        )
    ]});
    let mut stand = stand(&db.pool, vec![Ok(answer)]).await;
    stand
        .bot
        .set_now("2026-11-10T09:00:00Z".parse().expect("time"));

    stand.capture("маникюр завтра").await;

    stand.bot.press("Изменить 1").await;
    stand.bot.press("Сохранить").await;

    stand.bot.assert_screen_contains("Маникюр");
    assert!(
        !stand
            .bot
            .screen()
            .contains("У события без времени конец задаётся датой"),
        "saving without changes must not be refused:\n{}",
        stand.bot.screen()
    );

    stand.bot.press("Сохранить всё").await;

    let household = household_id(&db.pool, stand.bot.chat).await;
    let (due_at, end_at, due_date): (Option<DateTime<Utc>>, Option<DateTime<Utc>>, Option<String>) =
        sqlx::query_as(
            "SELECT due_at, end_at, due_date::text FROM items
             WHERE household_id = $1 AND title = 'Маникюр'",
        )
        .bind(household)
        .fetch_one(&db.pool)
        .await
        .expect("saved event");
    assert_eq!(due_at, None);
    assert_eq!(end_at, None);
    assert_eq!(due_date.as_deref(), Some("2026-11-11"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_on_a_tasks_list_defaults_capture_to_that_list() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::with(support::llm::v4::task("Покрасить забор"), "list", json!("Задачи"))
        ]}))],
    )
    .await;
    let dacha = add_tasks_list(&db.pool, stand.bot.chat, "Дача").await;

    stand.bot.text("/start").await;
    stand.bot.press("Все списки").await;
    stand.bot.press("Дача").await;
    stand.bot.assert_screen_contains("Дача · 0");
    stand
        .bot
        .assert_screen_contains("Напишите — добавлю в «Дача»");

    stand.bot.text("покрасить забор").await;
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM capture_jobs WHERE chat_id = $1
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("capture job payload");
    assert_eq!(
        payload["default_list_id"],
        json!(dacha),
        "the list screen must become the capture default"
    );

    assert_eq!(stand.work().await, Pass::Drafted);
    stand.bot.assert_screen_contains("Список: Дача");

    stand.bot.press("Сохранить всё").await;
    let saved: uuid::Uuid = sqlx::query_scalar(
        "SELECT i.list_id FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.title = 'Покрасить забор'",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("saved task");
    assert_eq!(saved, dacha);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ordinary_word_tasks_does_not_select_the_default_list_on_another_list() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::with(support::llm::v4::task("Полить цветы"), "list", json!("Задачи"))
        ]}))],
    )
    .await;
    let dacha = add_tasks_list(&db.pool, stand.bot.chat, "Дача").await;

    stand.bot.text("/start").await;
    stand.bot.press("Все списки").await;
    stand.bot.press("Дача").await;
    stand.bot.assert_screen_contains("Дача · 0");

    stand.bot.text("добавить задачи на выходные").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    stand.bot.assert_screen_contains("Список: Дача");
    stand.bot.press("Сохранить всё").await;
    let saved: uuid::Uuid = sqlx::query_scalar(
        "SELECT i.list_id FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.title = 'Полить цветы'",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("saved task");
    assert_eq!(
        saved, dacha,
        "the word «задачи» in its ordinary meaning must not pick the default list"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_explicit_list_selection_keeps_the_default_list() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::with(support::llm::v4::task("Полить цветы"), "list", json!("Задачи"))
        ]}))],
    )
    .await;
    let dacha = add_tasks_list(&db.pool, stand.bot.chat, "Дача").await;

    stand.bot.text("/start").await;
    stand.bot.press("Все списки").await;
    stand.bot.press("Дача").await;

    stand.bot.text("полить цветы в задачи").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    stand.bot.assert_screen_contains("Список: Задачи");
    stand.bot.press("Сохранить всё").await;
    let saved: uuid::Uuid = sqlx::query_scalar(
        "SELECT i.list_id FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.title = 'Полить цветы'",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("saved task");
    assert_ne!(saved, dacha);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_text_with_a_multiword_default_list_does_not_panic() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::with(support::llm::v4::task("Полить"), "list", json!("Домашние дела"))
        ]}))],
    )
    .await;
    add_tasks_list(&db.pool, stand.bot.chat, "Дача").await;
    let household = household_id(&db.pool, stand.bot.chat).await;
    sqlx::query(
        "UPDATE lists SET name = 'Домашние дела'
         WHERE household_id = $1 AND kind = 'tasks' AND is_default",
    )
    .bind(household)
    .execute(&db.pool)
    .await
    .expect("rename default list");

    stand.bot.text("/start").await;
    stand.bot.press("Все списки").await;
    stand.bot.press("Дача").await;

    stand.bot.text("полить").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    stand.bot.assert_screen_contains("Список: Дача");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_on_a_tasks_list_keeps_an_explicitly_named_other_list() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::with(support::llm::v4::task("Покрасить забор"), "list", json!("Работа"))
        ]}))],
    )
    .await;
    let dacha = add_tasks_list(&db.pool, stand.bot.chat, "Дача").await;
    let work = add_tasks_list(&db.pool, stand.bot.chat, "Работа").await;

    stand.bot.text("/start").await;
    stand.bot.press("Все списки").await;
    stand.bot.press("Дача").await;
    stand.bot.assert_screen_contains("Дача · 0");

    stand.bot.text("покрасить забор").await;
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM capture_jobs WHERE chat_id = $1
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("capture job payload");
    assert_eq!(payload["default_list_id"], json!(dacha));

    assert_eq!(stand.work().await, Pass::Drafted);
    stand.bot.assert_screen_contains("Список: Работа");
    assert_ne!(work, dacha);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_does_not_replace_an_open_editor() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![]).await;

    stand.bot.press("Добавить").await;
    stand.bot.text("Задача в редакторе").await;
    stand.bot.assert_has_button("💾 Сохранить");
    let jobs_before = stand.jobs().await;
    let calls_before = stand.ai.calls();

    stand.bot.text("покрасить забор").await;
    stand
        .bot
        .assert_screen_contains("Сначала сохраните или отмените правку");
    stand
        .bot
        .assert_screen_contains("Название: Задача в редакторе");
    stand.bot.assert_has_button("💾 Сохранить");
    assert_eq!(
        stand.jobs().await,
        jobs_before,
        "text must not enqueue a capture job while the editor is open"
    );
    assert_eq!(stand.ai.calls(), calls_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_button_press_does_not_enqueue_a_parse() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    stand.bot.assert_screen_contains("📋 Задачи · 0");
    let before = stand.last_outbox_seq().await;
    stand.bot.fake.clear_calls();

    stand.bot.text(ru::MENU_BUTTON).await;

    assert_eq!(stand.jobs().await, 0, "the button text must not be parsed");
    assert_eq!(stand.ai.calls(), 0, "the LLM must not be called");
    let rows = stand.outbox_since(before).await;
    assert!(
        rows.iter().any(|(kind, _)| kind == "delete"),
        "the button text must be deleted: {rows:?}"
    );
    assert!(
        !rows.iter().any(|(kind, _)| kind == "keyboard"),
        "the button press must not enqueue a carrier: {rows:?}"
    );
    assert!(
        !stand
            .bot
            .fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SendKeyboard { .. })),
        "no SendKeyboard after the button press"
    );
    stand.bot.assert_screen_contains("📋 Задачи · 0");
    assert!(
        !stand.bot.screen().contains("Разбираю сообщение"),
        "the button press must not show the parsing screen:\n{}",
        stand.bot.screen()
    );

    // Проход воркера ничего не разбирает: черновик не создаётся.
    assert_eq!(stand.work().await, Pass::Idle);
    assert_eq!(stand.household_items().await, 0);
    stand.bot.assert_screen_contains("📋 Задачи · 0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_all_creates_every_item_and_undo_removes_them() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    stand.capture("позвонить маме и купить молоко").await;

    stand.bot.press("Сохранить всё").await;
    stand.bot.assert_screen_contains("Сохранено: 2 позиции");
    stand.bot.assert_has_button("Отменить");
    assert_eq!(stand.household_items().await, 2);

    stand.bot.press("Отменить").await;
    stand.bot.assert_screen_contains("Отменил: 2 позиции");
    assert_eq!(stand.household_items().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn double_tap_on_save_creates_items_once() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    stand.capture("позвонить маме и купить молоко").await;

    let (message_id, html) = stand.bot.active();
    let save = support::telegram::buttons(&html)
        .into_iter()
        .find(|(label, _)| label.contains("Сохранить всё"))
        .expect("save button")
        .1;
    stand.bot.press_data(&save, message_id).await;
    stand.bot.press_data(&save, message_id).await;

    assert_eq!(stand.household_items().await, 2);
    stand.bot.assert_screen_contains("Сохранено: 2 позиции");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_an_item_changes_what_is_saved() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    stand.capture("позвонить маме и купить молоко").await;

    stand.bot.press("Удалить 1").await;
    stand.bot.assert_screen_contains("Разобрал: 1 позиция");
    assert!(!stand.bot.screen().contains("Позвонить маме"));

    stand.bot.press("Сохранить всё").await;
    assert_eq!(stand.household_items().await, 1);
    stand.bot.assert_screen_contains("Молоко");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_discards_the_draft() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    stand.capture("позвонить маме и купить молоко").await;

    stand.bot.press("Отмена").await;
    stand.bot.assert_screen_contains("Семья");
    assert_eq!(stand.household_items().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editing_an_item_goes_through_the_form_and_back_to_the_card() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    stand.capture("позвонить маме и купить молоко").await;

    stand.bot.press("Изменить 1").await;
    stand.bot.assert_screen_contains("Название: Позвонить маме");
    stand.bot.assert_screen_contains("Позвонить маме");
    for (label, _) in stand.bot.buttons() {
        assert!(!label.contains("Дальше"), "draft editor: {label}");
        assert!(!label.contains("Пропустить"), "draft editor: {label}");
    }

    stand.bot.press("Название").await;
    stand.bot.text("Позвонить бабушке").await;
    stand.bot.assert_screen_contains("Позвонить бабушке");

    stand.bot.press("Сохранить").await;
    stand.bot.assert_screen_contains("Разобрал: 2 позиции");
    stand.bot.assert_screen_contains("Позвонить бабушке");
    assert!(!stand.bot.screen().contains("Позвонить маме"));
    assert_eq!(stand.household_items().await, 0, "editing does not save");

    stand.bot.press("Сохранить всё").await;
    let titles: Vec<String> = sqlx::query_scalar(
        "SELECT i.title FROM items i JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 ORDER BY i.title",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("titles");
    assert_eq!(titles, ["Молоко", "Позвонить бабушке"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editing_a_draft_item_changes_only_the_draft_and_keeps_the_quote() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    let text = "позвонить маме и купить молоко";
    stand.capture(text).await;

    stand.bot.press("Изменить 1").await;
    stand.bot.assert_screen_contains("Название: Позвонить маме");
    stand.bot.press("Срок").await;
    stand.bot.press("Завтра").await;
    stand.bot.assert_screen_contains("Срок: Завтра");
    stand.bot.press("Сохранить").await;

    stand.bot.assert_screen_contains("Разобрал: 2 позиции");
    stand.bot.assert_screen_contains("Срок: завтра");
    let html = stand.bot.screen();
    assert!(
        html.contains("<blockquote>") && html.contains(text),
        "the quote must survive the return from the editor:\n{html}"
    );
    assert_eq!(
        stand.household_items().await,
        0,
        "editing a draft item creates nothing"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_the_edit_form_returns_to_the_unchanged_card() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    stand.capture("позвонить маме и купить молоко").await;

    stand.bot.press("Изменить 2").await;
    stand.bot.press("Отмена").await;

    stand.bot.assert_screen_contains("Разобрал: 2 позиции");
    stand.bot.assert_screen_contains("Молоко");
    let html = stand.bot.screen();
    assert!(
        html.contains("<blockquote>"),
        "the quote must survive cancelling the edit:\n{html}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft_item_without_a_list_requires_the_list_field() {
    let db = db().await;
    let items = json!({"items": [support::llm::v4::checklist("Проверка")]});
    let mut stand = stand(&db.pool, vec![Ok(items)]).await;
    stand.capture("сделать проверку").await;

    stand.bot.assert_screen_contains("Нет подходящего списка");
    stand.bot.press("Изменить 1").await;
    stand.bot.assert_screen_contains("В какой список?");

    stand.bot.press("Назад").await;
    stand.bot.press("Сохранить").await;
    stand.bot.assert_screen_contains("Выберите список.");
    stand.bot.assert_screen_contains("В какой список?");

    stand.bot.press("Задачи").await;
    stand.bot.assert_screen_contains("Список: Задачи");
    stand.bot.press("Сохранить").await;
    stand.bot.assert_screen_contains("Проверка");
    stand.bot.assert_screen_contains("Список: Задачи");
    assert_eq!(
        stand.household_items().await,
        0,
        "fixing a draft item creates nothing"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_draft_editor_returns_to_the_draft_without_a_card_promise() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    stand.capture("позвонить маме и купить молоко").await;

    stand.bot.press("Изменить 1").await;
    stand.bot.assert_screen_contains("Название: Позвонить маме");
    stand.bot.advance(Duration::minutes(16));
    stand.bot.text("Поздний ответ").await;

    stand.bot.assert_screen_contains("Правка устарела");
    stand.bot.assert_has_button("К черновику");
    assert!(
        stand.bot.find_button("Открыть карточку").is_none(),
        "a draft item is not a card:\n{}",
        stand.bot.screen()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_item_blocks_saving_until_it_is_removed() {
    let db = db().await;
    let past = json!({"items": [
        support::llm::v4::with(support::llm::v4::task("Оплатить счёт"), "date", support::llm::v4::date_ymd(&date_in_days(-5))),
        support::llm::v4::shopping("Хлеб")
    ]});
    let mut stand = stand(&db.pool, vec![Ok(past)]).await;
    stand.capture("оплатить счёт вчера, купить хлеб").await;

    stand.bot.assert_screen_contains("Дата уже прошла");
    assert!(
        stand.bot.find_button("Сохранить всё").is_none(),
        "{}",
        stand.bot.screen()
    );

    stand.bot.press("Удалить 1").await;
    stand.bot.assert_has_button("Сохранить всё");
    stand.bot.press("Сохранить всё").await;
    assert_eq!(stand.household_items().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_draft_is_not_saved() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    stand.capture("позвонить маме и купить молоко").await;

    stand.bot.advance(Duration::minutes(16));
    stand.bot.press("Сохранить всё").await;

    stand.bot.assert_screen_contains("Черновик устарел");
    assert_eq!(stand.household_items().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn too_long_text_is_not_queued() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![]).await;
    let before = stand.last_outbox_seq().await;

    stand.bot.text(&"а".repeat(2_001)).await;

    stand.bot.assert_screen_contains("слишком длинное");
    let rows = stand.outbox_since(before).await;
    assert!(
        rows.iter().any(|(kind, _)| kind == "delete"),
        "the rejected text must be deleted: {rows:?}"
    );
    assert!(
        !rows.iter().any(|(kind, _)| kind == "message"),
        "a rejection is a banner, not a separate message: {rows:?}"
    );
    assert_eq!(stand.jobs().await, 0);
    assert_eq!(stand.ai.calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_request_ends_the_job_with_an_explanation() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Err(LlmError::Rejected(400))]).await;

    stand.bot.text("позвонить маме").await;
    assert_eq!(stand.work().await, Pass::Dead);

    stand.bot.assert_screen_contains("Не получилось разобрать");
    assert_eq!(stand.ai.calls(), 1, "a rejected request is not retried");
    assert_eq!(stand.household_items().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_is_not_retried() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Err(LlmError::Timeout)]).await;

    stand.bot.text("позвонить маме").await;
    assert_eq!(stand.work().await, Pass::Dead);

    assert_eq!(stand.ai.calls(), 1);
    stand.bot.assert_screen_contains("Не получилось разобрать");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_error_is_retried_with_backoff_and_then_succeeds() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Err(LlmError::Server(503)), Ok(two_items())]).await;

    stand.bot.text("позвонить маме и купить молоко").await;
    let first = stand.work().await;
    assert!(matches!(first, Pass::Retry(_)), "{first:?}");
    // Пока идёт повтор, пользователь по-прежнему видит ожидание.
    stand.bot.assert_screen_contains("Разбираю сообщение");
    assert_eq!(stand.work().await, Pass::Idle, "backoff has not elapsed");

    stand.bot.advance(Duration::seconds(30));
    assert_eq!(stand.work().await, Pass::Drafted);
    stand.bot.assert_screen_contains("Разобрал: 2 позиции");
    assert_eq!(stand.ai.calls(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistent_server_errors_exhaust_attempts() {
    let db = db().await;
    let answers = (0..MAX_ATTEMPTS)
        .map(|_| Err(LlmError::Transport))
        .collect();
    let mut stand = stand(&db.pool, answers).await;

    stand.bot.text("позвонить маме").await;
    let mut last = Pass::Idle;
    for _ in 0..MAX_ATTEMPTS {
        stand.bot.advance(Duration::minutes(5));
        last = stand.work().await;
    }

    assert_eq!(last, Pass::Dead);
    assert_eq!(stand.ai.calls(), MAX_ATTEMPTS as usize);
    stand.bot.assert_screen_contains("Не получилось разобрать");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_slots_unavailable_open_the_editor_with_the_source_text() {
    let db = db().await;
    let primary = StubAi::new(vec![Err(LlmError::Transport)]);
    let fallback = StubAi::new(vec![Err(LlmError::Transport)]);
    let chain = Arc::new(support::llm::chain(primary.clone(), Some(fallback.clone())));
    let mut stand =
        stand_with_chain(&db.pool, primary.clone(), chain, DEFAULT_DAILY_QUOTA, true).await;
    let text = "позвонить маме и купить молоко";

    stand.bot.text(text).await;
    let mut last = Pass::Idle;
    for _ in 0..MAX_ATTEMPTS {
        stand.bot.advance(Duration::minutes(5));
        last = stand.work().await;
    }
    assert_eq!(last, Pass::Dead, "all transport attempts are exhausted");

    stand.bot.assert_screen_contains("Не получилось разобрать");
    stand.bot.assert_screen_contains(text);
    assert_eq!(primary.calls(), MAX_ATTEMPTS as usize);
    assert_eq!(fallback.calls(), MAX_ATTEMPTS as usize);
    assert_eq!(stand.household_items().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_slots_bad_json_open_manual_editing_and_count_validation_failures() {
    let db = db().await;
    let primary = StubAi::new(vec![Ok(json!({"unexpected": true}))]);
    let fallback = StubAi::new(vec![Ok(json!({"nope": []}))]);
    let chain = Arc::new(support::llm::chain(primary.clone(), Some(fallback.clone())));
    let mut stand =
        stand_with_chain(&db.pool, primary.clone(), chain, DEFAULT_DAILY_QUOTA, true).await;
    let failures_before = validation_failures();

    stand.bot.text("секретная заметка").await;
    assert_eq!(stand.work().await, Pass::Dead);

    stand.bot.assert_screen_contains("Не получилось разобрать");
    stand.bot.assert_screen_contains("секретная заметка");
    assert_eq!(primary.calls(), 1, "the same slot must not be called twice");
    assert_eq!(fallback.calls(), 1);
    assert_eq!(stand.household_items().await, 0);
    assert!(
        validation_failures() >= failures_before + 2.0,
        "both rejected answers must count as validation failures"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_json_answer_without_a_fallback_degrades_after_one_call() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(json!({"unexpected": true}))]).await;
    let text = "секретная заметка";

    stand.bot.text(text).await;
    assert_eq!(stand.work().await, Pass::Dead);

    stand.bot.assert_screen_contains("Не получилось разобрать");
    stand.bot.assert_screen_contains(text);
    assert_eq!(
        stand.ai.calls(),
        1,
        "the only slot must not be called twice"
    );
    assert_eq!(stand.household_items().await, 0);

    let household = household_id(&db.pool, stand.bot.chat).await;
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM llm_runs WHERE household_id = $1")
        .bind(household)
        .fetch_one(&db.pool)
        .await
        .expect("llm runs");
    assert_eq!(runs, 1, "the rejected answer is logged once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_breaker_does_not_call_the_llm_or_write_an_llm_run() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    support::llm::open_primary(&stand.chain, stand.bot.now);

    stand.bot.text("позвонить маме").await;
    assert_eq!(stand.work().await, Pass::Dead);

    assert_eq!(stand.ai.calls(), 0, "the LLM must not be called while open");
    stand.bot.assert_screen_contains("временно недоступен");
    stand.bot.assert_screen_contains("позвонить маме");
    assert_eq!(stand.household_items().await, 0);

    let household = household_id(&db.pool, stand.bot.chat).await;
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM llm_runs WHERE household_id = $1")
        .bind(household)
        .fetch_one(&db.pool)
        .await
        .expect("llm runs");
    assert_eq!(
        runs, 0,
        "a skipped LLM call must not write a run and must not spend quota"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rescuing_fallback_creates_a_normal_draft_and_spends_one_quota_unit() {
    let db = db().await;
    let primary = StubAi::new(vec![Err(LlmError::Transport)]);
    let fallback = StubAi::new(vec![Ok(two_items())]);
    let chain = Arc::new(support::llm::chain(primary.clone(), Some(fallback.clone())));
    let mut stand =
        stand_with_chain(&db.pool, primary.clone(), chain, DEFAULT_DAILY_QUOTA, true).await;

    stand.bot.text("позвонить маме и купить молоко").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    stand.bot.assert_screen_contains("Разобрал: 2 позиции");
    stand.bot.assert_screen_contains("Позвонить маме");
    stand.bot.assert_screen_contains("Молоко");
    let screen = stand.bot.screen();
    assert!(
        !screen.contains("недоступен") && !screen.contains("Не получилось"),
        "a rescued parse must not report an unavailable LLM: {screen}"
    );
    assert_eq!(primary.calls(), 1);
    assert_eq!(fallback.calls(), 1);

    let household = household_id(&db.pool, stand.bot.chat).await;
    let runs: Vec<(Option<String>, Option<i16>)> = sqlx::query_as(
        "SELECT slot, attempt FROM llm_runs WHERE household_id = $1 ORDER BY attempt",
    )
    .bind(household)
    .fetch_all(&db.pool)
    .await
    .expect("llm runs");
    assert_eq!(
        runs,
        vec![
            (Some("primary".to_owned()), Some(1)),
            (Some("fallback".to_owned()), Some(2)),
        ]
    );
    let mut conn = db.pool.acquire().await.expect("connection");
    assert_eq!(
        tasklerq::storage::repositories::llm_runs::count_since(
            &mut conn,
            household,
            Utc::now() - Duration::hours(24),
        )
        .await
        .expect("quota"),
        1,
        "a run through two slots spends one quota unit"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn too_many_items_asks_to_split_the_text() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(too_many_items())]).await;

    stand.bot.text("очень длинный список дел").await;
    assert_eq!(stand.work().await, Pass::Dead);

    stand.bot.assert_screen_contains("Разделите его на части");
    assert_eq!(stand.household_items().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn too_many_items_do_not_open_the_circuit_breaker() {
    let db = db().await;
    let mut answers: Vec<Result<Value, LlmError>> = (0..5).map(|_| Ok(too_many_items())).collect();
    answers.push(Ok(two_items()));
    let mut stand = stand(&db.pool, answers).await;

    for number in 1..=5 {
        stand
            .bot
            .text(&format!("очень длинный список {number}"))
            .await;
        assert_eq!(stand.work().await, Pass::Dead);
        stand.bot.assert_screen_contains("Разделите его на части");
        stand.bot.press("Отмена").await;
    }

    // Пользовательская ошибка не расходует порог предохранителя: шестое
    // сообщение всё ещё уходит в LLM.
    stand.capture("шестое дело").await;
    assert_eq!(stand.ai.calls(), 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answer_without_items_says_nothing_was_found() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(json!({"items": []}))]).await;

    stand.bot.text("привет").await;
    assert_eq!(stand.work().await, Pass::Dead);

    stand.bot.assert_screen_contains("Не нашёл в сообщении");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_text_does_not_outlive_the_job() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    stand.capture("секретная заметка про подарок").await;

    let leaked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM capture_jobs WHERE payload::text LIKE '%подарок%'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("count");
    assert_eq!(leaked, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn card_shows_the_due_date_the_domain_will_assign_to_a_series() {
    let db = db().await;
    let series = json!({"items": [
        support::llm::v4::with(support::llm::v4::task("Выгулять собаку"), "repeat", support::llm::v4::repeat("daily", Vec::new()))
    ]});
    let mut stand = stand(&db.pool, vec![Ok(series)]).await;
    stand.capture("каждый день выгуливать собаку").await;

    stand.bot.assert_screen_contains("Срок: сегодня");
    stand.bot.assert_screen_contains("Повторение: Каждый день");

    stand.bot.press("Сохранить всё").await;
    let due: Vec<Option<chrono::NaiveDate>> = sqlx::query_scalar(
        "SELECT i.due_date FROM items i JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("due");
    assert_eq!(due.len(), 1);
    assert!(due[0].is_some(), "the saved item has the shown due date");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ambiguous_assignee_asks_and_the_choice_updates_the_draft_without_llm() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::with(support::llm::v4::shopping("Торт"), "assignee", json!("Алексей"))
        ]}))],
    )
    .await;
    let household = household_id(&db.pool, stand.bot.chat).await;
    rename_member(&db.pool, stand.bot.chat, "Алексей", "alex_a").await;
    let chosen = add_member(&db.pool, household, "Алексей", "alex_b").await;

    stand.capture("назначить Алексею купить торт").await;

    stand.bot.assert_screen_contains("Какой исполнитель");
    stand.bot.assert_has_button("alex_a");
    stand.bot.assert_has_button("alex_b");
    assert!(
        stand.bot.find_button("Сохранить всё").is_none(),
        "ambiguous assignee must block saving:\n{}",
        stand.bot.screen()
    );
    let calls = stand.ai.calls();

    stand.bot.press("alex_b").await;

    assert_eq!(
        stand.ai.calls(),
        calls,
        "the answer must not call the LLM again"
    );
    assert!(!stand.bot.screen().contains("Какой исполнитель"));
    stand.bot.assert_has_button("Сохранить всё");

    stand.bot.press("Сохранить всё").await;
    let assignee: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT i.assignee_user_id FROM items i JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("assignee");
    assert_eq!(assignee, Some(chosen));
}

/// Карточка с прошедшей датой и вопросом о сроке.
async fn ambiguous_date_stand(db: &support::TestDb) -> (Stand, chrono::NaiveDate) {
    let timezone = chrono_tz::Europe::Moscow;
    let today = Utc::now().with_timezone(&timezone).date_naive();
    let past = (today - Duration::days(2)).format("%Y-%m-%d").to_string();
    let answer = json!({"items": [
        support::llm::v4::with(support::llm::v4::task("Оплатить счёт"), "date", support::llm::v4::date_ymd(&past))
    ]});
    let mut stand = stand(&db.pool, vec![Ok(answer)]).await;
    stand.capture("оплатить счёт позавчера").await;
    (stand, today)
}

async fn saved_due_date(stand: &Stand) -> Option<chrono::NaiveDate> {
    sqlx::query_scalar(
        "SELECT i.due_date FROM items i JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1",
    )
    .bind(stand.bot.chat)
    .fetch_one(&stand.bot.pool)
    .await
    .expect("due date")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ambiguous_date_offers_today_and_tomorrow_without_guessing() {
    let db = db().await;
    let (mut stand, today) = ambiguous_date_stand(&db).await;

    stand.bot.assert_screen_contains("Уточните срок");
    stand.bot.assert_has_button("Сегодня");
    stand.bot.assert_has_button("Завтра");
    stand.bot.assert_has_button("Выбрать дату");
    assert!(
        stand.bot.find_button("Сохранить всё").is_none(),
        "an ambiguous date must block saving:\n{}",
        stand.bot.screen()
    );
    let calls = stand.ai.calls();

    stand.bot.press("Завтра").await;

    assert_eq!(
        stand.ai.calls(),
        calls,
        "the answer must not call the LLM again"
    );
    assert!(!stand.bot.screen().contains("Уточните срок"));
    stand.bot.assert_has_button("Сохранить всё");

    stand.bot.press("Сохранить всё").await;
    assert_eq!(
        saved_due_date(&stand).await,
        Some(today + Duration::days(1))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn choosing_today_saves_todays_due_date() {
    let db = db().await;
    let (mut stand, today) = ambiguous_date_stand(&db).await;

    stand.bot.press("Сегодня").await;

    assert!(!stand.bot.screen().contains("Уточните срок"));
    stand.bot.assert_has_button("Сохранить всё");
    stand.bot.press("Сохранить всё").await;
    assert_eq!(saved_due_date(&stand).await, Some(today));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn choosing_a_date_opens_the_form_on_the_due_step() {
    let db = db().await;
    let (mut stand, _) = ambiguous_date_stand(&db).await;

    stand.bot.press("Выбрать дату").await;

    stand.bot.assert_screen_contains("Когда сделать?");
    stand.bot.assert_has_button("📅 Дата и время");
    assert_eq!(
        stand.ai.calls(),
        1,
        "opening the form must not parse the text again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_three_clarifications_the_bot_offers_manual_editing() {
    let db = db().await;
    let items: Vec<Value> = (0..4)
        .map(|n| {
            json!(support::llm::v4::with(
                support::llm::v4::task(&format!("Дело {n}")),
                "assignee",
                json!("Алексей")
            ))
        })
        .collect();
    let mut stand = stand(&db.pool, vec![Ok(json!({"items": items}))]).await;
    let household = household_id(&db.pool, stand.bot.chat).await;
    rename_member(&db.pool, stand.bot.chat, "Алексей", "alex_a").await;
    add_member(&db.pool, household, "Алексей", "alex_b").await;

    stand.capture("четыре дела для Алексея").await;

    for _ in 0..3 {
        stand.bot.assert_screen_contains("Какой исполнитель");
        stand.bot.press("alex_b").await;
    }

    stand
        .bot
        .assert_screen_contains("Больше не буду уточнять автоматически");
    stand.bot.assert_screen_contains("Изменить");
    assert!(
        stand.bot.find_button("alex_b").is_none(),
        "no fourth question expected:\n{}",
        stand.bot.screen()
    );
    assert_eq!(stand.ai.calls(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_parse_opens_the_manual_form_with_the_source_text() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Err(LlmError::Rejected(400))]).await;

    stand.bot.text("купить молоко").await;
    assert_eq!(stand.work().await, Pass::Dead);

    stand
        .bot
        .assert_screen_contains("Не получилось разобрать сообщение");
    stand.bot.assert_screen_contains("Название: купить молоко");
    stand.bot.assert_screen_contains("Список: Задачи");
    for (label, _) in stand.bot.buttons() {
        assert!(!label.contains("Дальше"), "quick form: {label}");
        assert!(!label.contains("Пропустить"), "quick form: {label}");
    }
    stand.bot.assert_has_button("Сохранить");
    assert_eq!(stand.ai.calls(), 1);

    stand.bot.press("Сохранить").await;
    assert_eq!(stand.household_items().await, 1, "saving creates the task");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn circuit_breaker_skips_the_llm_after_five_failures_and_recovers() {
    let db = db().await;
    let mut answers: Vec<Result<Value, LlmError>> =
        (0..5).map(|_| Err(LlmError::Rejected(400))).collect();
    answers.push(Ok(two_items()));
    let mut stand = stand(&db.pool, answers).await;

    for number in 1..=5 {
        stand.bot.text(&format!("дело {number}")).await;
        assert_eq!(stand.work().await, Pass::Dead);
        stand
            .bot
            .assert_screen_contains(&format!("Название: дело {number}"));
        stand.bot.press("Отмена").await;
    }
    assert_eq!(stand.ai.calls(), 5);

    // Предохранитель разомкнут: шестое сообщение не уходит в LLM, а сразу
    // открывает ручную форму с исходным текстом.
    stand.bot.text("дело 6").await;
    assert_eq!(stand.work().await, Pass::Dead);
    assert_eq!(stand.ai.calls(), 5, "the LLM must not be called while open");
    stand.bot.assert_screen_contains("временно недоступен");
    stand.bot.assert_screen_contains("дело 6");
    stand.bot.press("Отмена").await;

    // Через две минуты разбор снова разрешён.
    stand.bot.advance(Duration::minutes(2));
    stand.bot.text("дело 7").await;
    assert_eq!(stand.work().await, Pass::Drafted);
    assert_eq!(stand.ai.calls(), 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_successful_parse_resets_the_breaker_failure_count() {
    let db = db().await;
    let answers = vec![
        Err(LlmError::Rejected(400)),
        Err(LlmError::Rejected(400)),
        Err(LlmError::Rejected(400)),
        Err(LlmError::Rejected(400)),
        Ok(two_items()),
        Err(LlmError::Rejected(400)),
        Ok(two_items()),
    ];
    let mut stand = stand(&db.pool, answers).await;

    for number in 1..=4 {
        stand.bot.text(&format!("дело {number}")).await;
        assert_eq!(stand.work().await, Pass::Dead);
        stand.bot.press("Отмена").await;
    }

    // Успешный разбор обнуляет счётчик ошибок.
    stand.capture("дело 5").await;
    stand.bot.press("Отмена").await;

    stand.bot.text("дело 6").await;
    assert_eq!(stand.work().await, Pass::Dead);
    stand.bot.press("Отмена").await;

    // Без сброса счётчика пятая ошибка разомкнула бы предохранитель.
    stand.capture("дело 7").await;
    assert_eq!(stand.ai.calls(), 7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn more_than_ten_parses_per_minute_are_rejected_without_llm() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![]).await;

    for number in 1..=PARSES_PER_MINUTE {
        stand.bot.text(&format!("дело {number}")).await;
    }
    assert_eq!(stand.jobs().await, PARSES_PER_MINUTE);

    let before = stand.last_outbox_seq().await;
    stand.bot.text("дело 11").await;
    stand.bot.assert_screen_contains("Слишком много сообщений");
    let rows = stand.outbox_since(before).await;
    assert!(
        rows.iter().any(|(kind, _)| kind == "delete"),
        "the rejected text must be deleted: {rows:?}"
    );
    assert!(
        !rows.iter().any(|(kind, _)| kind == "message"),
        "a rejection is a banner, not a separate message: {rows:?}"
    );
    assert_eq!(stand.jobs().await, PARSES_PER_MINUTE);
    assert_eq!(stand.ai.calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daily_quota_stops_parsing_and_opens_the_manual_form() {
    let db = db().await;
    let mut stand = stand_with_quota(&db.pool, vec![Ok(two_items()), Ok(two_items())], 2).await;

    stand.bot.text("первое дело").await;
    assert_eq!(stand.work().await, Pass::Drafted);
    stand.bot.text("второе дело").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    stand.bot.text("третье дело").await;
    assert_eq!(stand.work().await, Pass::Dead);
    assert_eq!(stand.ai.calls(), 2, "the quota must block the LLM call");
    stand
        .bot
        .assert_screen_contains("автоматический разбор закончился");
    stand.bot.assert_screen_contains("третье дело");
    stand.bot.assert_has_button("Сохранить");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_ignores_runs_older_than_a_day() {
    let db = db().await;
    let mut stand = stand_with_quota(&db.pool, vec![Ok(two_items()), Ok(two_items())], 1).await;

    stand.capture("первое дело").await;
    let household = household_id(&db.pool, stand.bot.chat).await;
    sqlx::query("UPDATE llm_runs SET created_at = $2 WHERE household_id = $1")
        .bind(household)
        .bind(stand.bot.now - Duration::hours(25))
        .execute(&db.pool)
        .await
        .expect("age the run");

    stand.capture("второе дело").await;
    assert_eq!(stand.ai.calls(), 2, "the quota is a rolling day");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_llm_opens_the_manual_form_without_queueing() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;

    stand.bot.text("купить хлеб").await;

    stand.bot.assert_screen_contains("Название: купить хлеб");
    stand.bot.assert_screen_contains("купить хлеб");
    assert_eq!(stand.jobs().await, 0);
    assert_eq!(stand.ai.calls(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_queued_before_the_chain_disappeared_finishes_as_llm_disabled() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![]).await;

    // Задание поставлено при снимке с цепочкой.
    stand.bot.text("купить молоко").await;
    assert_eq!(stand.jobs().await, 1);

    // Цепочку убрали до обработки: воркер обязан взять снимок заново.
    stand.llm.store(LlmSnapshot::for_tests_without_settings(
        None,
        DEFAULT_DAILY_QUOTA,
    ));

    assert_eq!(stand.work().await, Pass::Dead);
    assert_eq!(stand.ai.calls(), 0, "the disabled llm must not be called");
    stand.bot.assert_screen_contains("Название: купить молоко");

    let (status, error, attempts): (String, Option<String>, i32) = sqlx::query_as(
        "SELECT status::text, last_error, attempts FROM capture_jobs WHERE chat_id = $1",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("capture job");
    assert_eq!(status, "dead");
    assert_eq!(error.as_deref(), Some("llm_disabled"));
    assert_eq!(attempts, 1, "llm_disabled must not be retried");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn split_without_llm_reports_parts_that_failed_validation() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;
    let long = "я".repeat(201);

    stand.bot.press("Покупки").await;
    stand.bot.text(&format!("хлеб, {long}")).await;

    stand.bot.assert_screen_contains("Добавлено без разбора");
    stand
        .bot
        .assert_screen_contains("Не добавлено (слишком длинное название)");
    let items: Vec<String> = sqlx::query_scalar(
        "SELECT i.title FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("items");
    assert_eq!(items, vec!["хлеб".to_owned()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn split_without_llm_reports_when_every_part_failed_validation() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;
    let long = "я".repeat(201);

    stand.bot.press("Покупки").await;
    stand.bot.text(&long).await;

    stand
        .bot
        .assert_screen_contains("Не добавлено (слишком длинное название)");
    assert!(
        !stand.bot.screen().contains("Не нашёл в сообщении покупок"),
        "skipped parts must not read as an empty message:\n{}",
        stand.bot.screen()
    );
    assert_eq!(stand.household_items().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn split_without_llm_is_limited_to_twenty_positions() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;
    let text: Vec<String> = (0..21).map(|number| format!("покупка {number}")).collect();

    stand.bot.press("Покупки").await;
    stand.bot.text(&text.join(", ")).await;

    stand
        .bot
        .assert_screen_contains("Слишком много позиций: не больше 20 за раз. Разделите текст");
    assert_eq!(
        stand.household_items().await,
        0,
        "nothing may be created over the limit"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn split_without_llm_checks_the_text_length() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;

    stand.bot.press("Покупки").await;
    stand.bot.text(&"я".repeat(2_001)).await;

    stand
        .bot
        .assert_screen_contains("Сообщение слишком длинное");
    assert_eq!(stand.household_items().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn split_without_llm_is_not_limited_by_the_parse_rate() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;

    stand.bot.press("Покупки").await;
    for number in 1..=11 {
        stand.bot.text(&format!("покупка {number}")).await;
    }

    assert!(
        !stand.bot.screen().contains("Слишком много сообщений"),
        "splitting must not be limited by the parse rate:\n{}",
        stand.bot.screen()
    );
    assert_eq!(stand.household_items().await, 11);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn time_that_passes_while_the_draft_waits_is_shown_as_an_error() {
    let db = db().await;
    // Срок через пять минут: при разборе он в будущем.
    let soon = Utc::now().with_timezone(&chrono_tz::Europe::Moscow) + Duration::minutes(5);
    let answer = json!({"items": [
        support::llm::v4::with(support::llm::v4::with(support::llm::v4::task("Позвонить"), "date", support::llm::v4::date_ymd(&soon.format("%Y-%m-%d").to_string())), "time", json!(soon.format("%H:%M").to_string())),
        support::llm::v4::shopping("Хлеб")
    ]});
    let mut stand = stand(&db.pool, vec![Ok(answer)]).await;
    stand
        .capture("позвонить через пять минут и купить хлеб")
        .await;
    stand.bot.assert_has_button("Сохранить всё");

    // Черновик живёт 15 минут, но срок задачи наступает раньше.
    stand.bot.advance(Duration::minutes(8));
    stand.bot.press("Сохранить всё").await;

    // Ничего не сохранено, карточка объясняет причину и предлагает исправить.
    assert_eq!(stand.household_items().await, 0);
    stand.bot.assert_screen_contains("уже прош");
    assert!(stand.bot.find_button("Сохранить всё").is_none());
    stand.bot.assert_has_button("Изменить 1");

    // Удаление просроченного элемента возвращает возможность сохранить остальное.
    stand.bot.press("Удалить 1").await;
    stand.bot.assert_has_button("Сохранить всё");
    stand.bot.press("Сохранить всё").await;
    assert_eq!(stand.household_items().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_processing_screen_quotes_the_source_text_without_storing_it_in_the_view() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    let text = "завтра купить молоко и хлеб";

    stand.bot.text(text).await;

    let html = stand.bot.screen();
    let quote = html.find("<blockquote>").expect("quote block");
    let status = html.find("Разбираю сообщение").expect("processing status");
    assert!(quote < status, "the quote must come first:\n{html}");
    assert!(
        html.contains(text),
        "the quote must contain the text:\n{html}"
    );

    let state = stand.view_state().await;
    assert!(
        !state.contains(text) && !state.contains("молоко") && !state.contains("купить"),
        "the source text must not be stored in telegram_views.state: {state}"
    );
    assert!(
        state.contains("job_id"),
        "the view keeps the job id: {state}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_draft_card_quotes_the_source_text_without_storing_it_in_the_view() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    let text = "позвонить маме и купить молоко";

    stand.capture(text).await;

    let html = stand.bot.screen();
    let quote = html.find("<blockquote>").expect("quote block");
    let heading = html.find("Разобрал: 2 позиции").expect("card heading");
    assert!(quote < heading, "the quote must come first:\n{html}");
    assert!(
        html.contains(text),
        "the quote must contain the text:\n{html}"
    );

    let state = stand.view_state().await;
    assert!(
        !state.contains(text) && !state.contains("молоко") && !state.contains("позвонить"),
        "the source text must not be stored in telegram_views.state: {state}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_quote_survives_removing_and_editing_draft_items() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    let text = "позвонить маме и купить молоко";
    stand.capture(text).await;

    stand.bot.press("Удалить 1").await;
    let html = stand.bot.screen();
    assert!(html.contains("<blockquote>"), "after removal:\n{html}");
    assert!(html.contains(text), "after removal:\n{html}");

    stand.bot.press("Изменить 1").await;
    stand.bot.press("Сохранить").await;
    let html = stand.bot.screen();
    assert!(html.contains("<blockquote>"), "after editing:\n{html}");
    assert!(html.contains(text), "after editing:\n{html}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_source_text_is_collapsed_in_the_quote() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    let text = "строка один\nстрока два\nстрока три\nстрока четыре";

    stand.bot.text(text).await;

    let html = stand.bot.screen();
    assert!(
        html.contains("<blockquote expandable>"),
        "four lines must collapse:\n{html}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_quote_escapes_markup_on_the_processing_screen_and_in_the_card() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    let text = "<b>x</b> & y";
    let escaped = "&lt;b&gt;x&lt;/b&gt; &amp; y";

    stand.bot.text(text).await;
    let processing = stand.bot.screen();
    assert!(
        processing.contains(escaped),
        "the processing quote must be escaped:\n{processing}"
    );
    assert!(
        !processing.contains("<b>x</b>"),
        "the processing quote must not contain raw markup:\n{processing}"
    );

    assert_eq!(stand.work().await, Pass::Drafted);
    let card = stand.bot.screen();
    assert!(
        card.contains(escaped),
        "the draft card quote must be escaped:\n{card}"
    );
    assert!(
        !card.contains("<b>x</b>"),
        "the draft card quote must not contain raw markup:\n{card}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_source_text_is_collapsed_in_the_draft_card_quote() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    let text = "строка один\nстрока два\nстрока три\nстрока четыре";

    stand.capture(text).await;

    let html = stand.bot.screen();
    assert!(
        html.contains("<blockquote expandable>"),
        "four lines must collapse in the draft card too:\n{html}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_drafts_do_not_quote_the_source_text() {
    let db = db().await;
    let text = "позвонить маме и купить молоко";

    let mut saved = stand(&db.pool, vec![Ok(two_items())]).await;
    saved.capture(text).await;
    saved.bot.press("Сохранить всё").await;
    saved.bot.assert_screen_contains("Сохранено: 2 позиции");
    assert!(!saved.bot.screen().contains("<blockquote>"));

    let mut cancelled = stand(&db.pool, vec![Ok(two_items())]).await;
    cancelled.capture(text).await;
    cancelled.bot.press("Отмена").await;
    assert!(!cancelled.bot.screen().contains("<blockquote>"));

    let mut expired = stand(&db.pool, vec![Ok(two_items())]).await;
    expired.capture(text).await;
    expired.bot.advance(Duration::minutes(16));
    expired.bot.press("Сохранить всё").await;
    expired.bot.assert_screen_contains("Черновик устарел");
    assert!(!expired.bot.screen().contains("<blockquote>"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_processing_view_without_a_job_is_shown_without_a_quote() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;

    // Состояние, сохранённое до выкатки: без `job_id`.
    sqlx::query(
        "UPDATE telegram_views SET state = '{\"t\": \"processing\"}'::jsonb WHERE chat_id = $1",
    )
    .bind(stand.bot.chat)
    .execute(&db.pool)
    .await
    .expect("old view state");

    stand.bot.text("/nonsense").await;

    let html = stand.bot.screen();
    assert!(html.contains("Разбираю сообщение"), "{html}");
    assert!(!html.contains("<blockquote>"), "{html}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quick_form_switches_to_a_shopping_list_and_saves_there() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;

    stand.bot.text("купить молоко 2 л").await;
    stand
        .bot
        .assert_screen_contains("Название: купить молоко 2 л");
    stand.bot.assert_has_button("Список");
    stand.bot.press("Список").await;
    stand.bot.assert_screen_contains("В какой список?");
    stand.bot.press("Покупки").await;

    // Предпросмотр покупки: количество вместо приоритета, название сохранено.
    stand.bot.assert_screen_contains("купить молоко 2 л");
    stand.bot.assert_screen_contains("Количество:");
    assert!(!stand.bot.screen().contains("Приоритет"));

    stand.bot.press("Сохранить").await;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT i.title, l.kind::text
         FROM items i
         JOIN lists l ON l.id = i.list_id
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL
         ORDER BY i.title",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("items");
    assert_eq!(
        rows,
        vec![("купить молоко 2 л".to_owned(), "shopping".to_owned())],
        "the item must go to the shopping list, not to the default tasks list"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quick_form_can_pick_another_tasks_list_without_changing_the_type() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;
    let second = add_second_tasks_list(&db.pool, stand.bot.chat).await;

    stand.bot.text("позвонить маме").await;
    stand.bot.press("Список").await;
    stand.bot.press("Работа").await;

    stand.bot.assert_screen_contains("Приоритет");
    assert!(!stand.bot.screen().contains("Количество:"));
    stand.bot.press("Сохранить").await;

    let saved: Vec<(String, uuid::Uuid)> = sqlx::query_as(
        "SELECT i.title, i.list_id
         FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("items");
    assert_eq!(saved, vec![("позвонить маме".to_owned(), second)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_to_shopping_drops_task_fields_and_back() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;

    stand.bot.text("позвонить маме").await;
    stand.bot.press("Срок").await;
    stand.bot.press("Завтра").await;
    stand.bot.assert_screen_contains("Срок: Завтра");
    stand.bot.press("Теги").await;
    stand.bot.press("Новый тег").await;
    stand.bot.text("дом").await;
    stand.bot.press("Применить").await;
    stand.bot.assert_screen_contains("Теги: дом");

    stand.bot.press("Список").await;
    stand.bot.press("Покупки").await;
    assert!(
        !stand.bot.screen().contains("Срок:"),
        "the shopping editor must not keep the task due date:\n{}",
        stand.bot.screen()
    );
    assert!(
        !stand.bot.screen().contains("Теги:"),
        "the shopping editor must not keep task tags:\n{}",
        stand.bot.screen()
    );
    stand.bot.assert_screen_contains("Количество:");

    // Обратно в задачу: поля покупки сброшены, поля задачи пусты.
    stand.bot.press("Список").await;
    stand.bot.press("Задачи").await;
    stand.bot.assert_screen_contains("Срок: без срока");
    stand.bot.assert_screen_contains("Теги: нет");

    // Покупка без срока и тегов сохраняется.
    stand.bot.press("Список").await;
    stand.bot.press("Покупки").await;
    stand.bot.press("Сохранить").await;
    let saved: (
        String,
        Option<chrono::NaiveDate>,
        Option<chrono::DateTime<Utc>>,
    ) = sqlx::query_as(
        "SELECT l.kind::text, i.due_date, i.due_at
             FROM items i
             JOIN lists l ON l.id = i.list_id
             JOIN users u ON u.household_id = i.household_id
             WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("item");
    assert_eq!(saved, ("shopping".to_owned(), None, None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_create_opens_the_editor_with_the_list_switch() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;

    stand.bot.press("Добавить").await;
    stand.bot.assert_screen_contains("Как назвать задачу?");
    stand.bot.text("Обычная задача").await;

    stand.bot.assert_screen_contains("Название: Обычная задача");
    stand.bot.assert_screen_contains("Список: Задачи");
    assert!(
        stand.bot.find_button("📋 Список").is_some(),
        "creation must offer the list switch:\n{}",
        stand.bot.screen()
    );
    assert!(
        stand.bot.find_button("Предпросмотр").is_none(),
        "creation must not have a preview step:\n{}",
        stand.bot.screen()
    );
}

async fn add_second_tasks_list(pool: &sqlx::PgPool, telegram_id: i64) -> uuid::Uuid {
    add_tasks_list(pool, telegram_id, "Работа").await
}

async fn add_tasks_list(pool: &sqlx::PgPool, telegram_id: i64, name: &str) -> uuid::Uuid {
    let household = household_id(pool, telegram_id).await;
    let list = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO lists (
             id, household_id, kind, name, is_default, is_archived, position,
             created_at, updated_at
         )
         VALUES ($1, $2, 'tasks', $3, false, false, 10, now(), now())",
    )
    .bind(list)
    .bind(household)
    .bind(name)
    .execute(pool)
    .await
    .expect("second tasks list");
    list
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quick_form_can_return_from_list_step_to_the_editor() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;

    stand.bot.text("позвонить маме").await;
    stand.bot.press("Список").await;
    stand.bot.assert_screen_contains("В какой список?");
    stand.bot.assert_has_button("Назад");

    stand.bot.press("Назад").await;
    stand.bot.assert_screen_contains("Название: позвонить маме");
    stand.bot.assert_screen_contains("Список: Задачи");

    let saved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("items");
    assert_eq!(saved, 0, "returning from the list must not save the form");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_editor_list_step_offers_lists_of_both_types() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;
    add_second_tasks_list(&db.pool, stand.bot.chat).await;

    stand.bot.press("Добавить").await;
    stand.bot.text("Обычная задача").await;
    stand.bot.press("Список").await;
    stand.bot.assert_screen_contains("В какой список?");

    let labels: Vec<String> = stand
        .bot
        .buttons()
        .into_iter()
        .map(|(label, _)| label)
        .collect();
    assert!(
        labels.iter().any(|label| label.contains("Работа")),
        "the editor must offer other task lists: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label.contains("📋 Задачи"))
            && labels.iter().any(|label| label.contains("🛒 Покупки")),
        "the editor switches the type through the list screen: {labels:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quick_purchase_to_task_drops_quantity_and_unit() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;

    stand.bot.text("Сыр").await;
    stand.bot.press("Список").await;
    stand.bot.press("Покупки").await;
    stand.bot.press("Количество").await;
    stand.bot.press("2").await;
    stand.bot.press("Единица").await;
    stand.bot.press("л").await;
    stand.bot.assert_screen_contains("Количество: 2 л");

    stand.bot.press("Список").await;
    stand.bot.press("Задачи").await;
    stand.bot.assert_screen_contains("Список: Задачи");
    assert!(
        !stand.bot.screen().contains("Количество:"),
        "the task editor must not keep the purchase quantity:\n{}",
        stand.bot.screen()
    );
    stand.bot.press("Сохранить").await;

    let saved: (String, Option<f64>, Option<String>) = sqlx::query_as(
        "SELECT l.kind::text, i.quantity::float8, i.unit
         FROM items i
         JOIN lists l ON l.id = i.list_id
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("item");
    assert_eq!(saved, ("tasks".to_owned(), None, None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quick_task_to_purchase_drops_priority_tags_and_recurrence() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;

    stand.bot.text("Полить цветы").await;
    stand.bot.press("Приоритет").await;
    stand.bot.press("Высокий").await;
    stand.bot.press("Теги").await;
    stand.bot.press("Новый тег").await;
    stand.bot.text("дом").await;
    stand.bot.press("Применить").await;
    stand.bot.assert_screen_contains("Теги: дом");
    stand.bot.press("Подзадачи").await;
    stand.bot.press("Применить").await;
    stand.bot.press("Повторение").await;
    stand.bot.press("Каждый день").await;
    stand.bot.press("Применить").await;
    stand.bot.assert_screen_contains("Повторение: Каждый день");

    stand.bot.press("Список").await;
    stand.bot.press("Покупки").await;
    assert!(!stand.bot.screen().contains("Приоритет"));
    stand.bot.assert_screen_contains("Количество:");
    stand.bot.press("Сохранить").await;

    let saved: (String, String, bool, i64) = sqlx::query_as(
        "SELECT l.kind::text, i.priority::text,
                i.recurrence_freq IS NOT NULL,
                (SELECT count(*) FROM item_tags it WHERE it.item_id = i.id)
         FROM items i
         JOIN lists l ON l.id = i.list_id
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("item");
    assert_eq!(
        saved,
        ("shopping".to_owned(), "normal".to_owned(), false, 0),
        "a purchase must not keep task-only fields"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quick_form_switching_to_shopping_finds_a_duplicate() {
    let db = db().await;
    let mut stand = stand_with(&db.pool, vec![], DEFAULT_DAILY_QUOTA, false).await;

    stand.bot.text("молоко").await;
    stand.bot.press("Список").await;
    stand.bot.press("Покупки").await;
    stand.bot.press("Сохранить").await;
    stand.bot.assert_screen_contains("Покупки · 1");

    // Возвращаемся в меню: на экране покупок без разбора текст сразу делится
    // на позиции, а не открывает редактор.
    stand.bot.press("Назад").await;
    stand.bot.text("Молоко").await;
    stand.bot.press("Список").await;
    stand.bot.press("Покупки").await;
    stand.bot.press("Сохранить").await;
    stand.bot.assert_screen_contains("уже есть в списке");

    let saved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("items");
    assert_eq!(saved, 1, "the duplicate must not be saved as a second item");
}

async fn shopping_list_id(pool: &PgPool, telegram_id: i64) -> uuid::Uuid {
    sqlx::query_scalar(
        "SELECT l.id FROM lists l
         JOIN users u ON u.household_id = l.household_id
         WHERE u.telegram_user_id = $1 AND l.kind = 'shopping' AND l.is_default
         LIMIT 1",
    )
    .bind(telegram_id)
    .fetch_one(pool)
    .await
    .expect("shopping list")
}

async fn seed_shopping_item(
    pool: &PgPool,
    telegram_id: i64,
    title: &str,
    quantity: f64,
    unit: &str,
) -> uuid::Uuid {
    let household = household_id(pool, telegram_id).await;
    let list = shopping_list_id(pool, telegram_id).await;
    let id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source,
             quantity, unit, position, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, 'open', 'normal', 'telegram', $5, $6, 1, now(), now())",
    )
    .bind(id)
    .bind(household)
    .bind(list)
    .bind(title)
    .bind(quantity)
    .bind(unit)
    .execute(pool)
    .await
    .expect("seeded shopping item");
    id
}

async fn tasks_list_id(pool: &PgPool, telegram_id: i64) -> uuid::Uuid {
    sqlx::query_scalar(
        "SELECT l.id FROM lists l
         JOIN users u ON u.household_id = l.household_id
         WHERE u.telegram_user_id = $1 AND l.kind = 'tasks' AND l.is_default
         LIMIT 1",
    )
    .bind(telegram_id)
    .fetch_one(pool)
    .await
    .expect("tasks list")
}

async fn seed_task_item(pool: &PgPool, telegram_id: i64, title: &str) -> uuid::Uuid {
    let household = household_id(pool, telegram_id).await;
    let list = tasks_list_id(pool, telegram_id).await;
    let id = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO items (
             id, household_id, list_id, title, status, priority, source,
             position, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, 'open', 'normal', 'telegram', 1, now(), now())",
    )
    .bind(id)
    .bind(household)
    .bind(list)
    .bind(title)
    .execute(pool)
    .await
    .expect("seeded task");
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_text_adds_positions_without_confirmation() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::with(support::llm::v4::with(support::llm::v4::shopping("Молоко"), "quantity", json!(2)), "unit", json!("л")),
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;
    let list = shopping_list_id(&db.pool, stand.bot.chat).await;

    stand.bot.press("Покупки").await;
    stand.bot.assert_screen_contains("Покупки · 0");

    stand.bot.text("молоко 2 л и хлеб").await;
    stand.bot.assert_screen_contains("Добавляю…");
    assert!(
        !stand.bot.screen().contains("Разбираю сообщение"),
        "the shopping list must stay on screen:\n{}",
        stand.bot.screen()
    );

    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM capture_jobs WHERE chat_id = $1
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("capture job payload");
    assert_eq!(payload["target"]["list_id"], json!(list));
    assert_eq!(payload["target"]["direct"], json!(true));
    assert!(
        payload.get("default_list_id").is_none(),
        "a direct job must carry only target: {payload}"
    );

    assert_eq!(stand.work().await, Pass::Drafted);

    stand
        .bot
        .assert_screen_contains("Добавлено: Молоко · 2 л, Хлеб");
    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(state["t"], json!("list"), "the screen must remain the list");

    let rows: Vec<(String, Option<f64>, Option<String>)> = sqlx::query_as(
        "SELECT i.title, i.quantity::float8, i.unit
         FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL
         ORDER BY i.title",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("items");
    assert_eq!(
        rows,
        vec![
            ("Молоко".to_owned(), Some(2.0), Some("л".to_owned())),
            ("Хлеб".to_owned(), Some(1.0), Some("шт".to_owned())),
        ]
    );

    let drafts: i64 = sqlx::query_scalar("SELECT count(*) FROM capture_drafts WHERE chat_id = $1")
        .bind(stand.bot.chat)
        .fetch_one(&db.pool)
        .await
        .expect("drafts");
    assert_eq!(drafts, 0, "purchases only must not create a draft");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_from_the_shopping_screen_keeps_the_list_with_a_banner() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и позвонить маме").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    // Покупка уже в списке, задача ждёт подтверждения в черновике.
    let saved: Vec<String> = sqlx::query_scalar(
        "SELECT i.title FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("items");
    assert_eq!(saved, vec!["Молоко".to_owned()]);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("list"),
        "the shopping list must stay on screen"
    );
    stand.bot.assert_screen_contains("Добавлено: Молоко");
    stand.bot.assert_screen_contains("Черновик готов");
    stand.bot.assert_has_button("Открыть");
    stand.bot.assert_has_button("Отменить");

    let parsed: Value = sqlx::query_scalar(
        "SELECT parsed FROM capture_drafts WHERE chat_id = $1
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("draft");
    assert_eq!(parsed["items"].as_array().expect("items").len(), 1);
    assert_eq!(parsed["items"][0]["title"], json!("Позвонить маме"));

    stand.bot.press("Открыть").await;
    stand.bot.assert_screen_contains("Разобрал: 1 позиция");
    stand.bot.assert_screen_contains("Позвонить маме");
    stand.bot.assert_has_button("Сохранить всё");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_draft_result_does_not_replace_the_settings_screen() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и позвонить маме").await;
    stand.bot.press("Назад").await;
    stand.bot.press("Настройки").await;

    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("settings"),
        "the settings screen must stay on screen"
    );
    stand
        .bot
        .assert_screen_contains("Добавлено в «Покупки»: Молоко");
    stand.bot.assert_screen_contains("Черновик готов");
    stand.bot.assert_has_button("Открыть");

    stand.bot.press("Открыть").await;
    stand.bot.assert_screen_contains("Разобрал: 1 позиция");
    stand.bot.assert_screen_contains("Позвонить маме");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_draft_result_does_not_replace_the_open_editor() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и позвонить маме").await;
    stand.bot.press("Назад").await;
    stand.bot.press("Добавить").await;
    stand.bot.text("Несохранённая задача").await;

    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(state["t"], json!("editor"), "the editor must stay open");
    stand.bot.assert_screen_contains("Несохранённая задача");
    stand
        .bot
        .assert_screen_contains("Добавлено в «Покупки»: Молоко");
    stand.bot.assert_screen_contains("Черновик готов");
    stand.bot.assert_has_button("Открыть");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_draft_result_opens_a_card_without_an_active_screen() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и позвонить маме").await;
    sqlx::query("DELETE FROM telegram_views WHERE chat_id = $1")
        .bind(stand.bot.chat)
        .execute(&db.pool)
        .await
        .expect("remove view");

    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("draft"),
        "without an active screen the draft card opens"
    );
    stand.bot.assert_screen_contains("Разобрал: 1 позиция");
    stand.bot.assert_screen_contains("Позвонить маме");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_for_a_deleted_list_falls_back_to_the_main_menu() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и позвонить маме").await;
    let list = shopping_list_id(&db.pool, stand.bot.chat).await;
    sqlx::query("UPDATE lists SET deleted_at = now() WHERE id = $1")
        .bind(list)
        .execute(&db.pool)
        .await
        .expect("delete the list while the job runs");

    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("menu"),
        "a banner for a deleted list must be shown over the main menu"
    );
    let screen = stand.bot.screen();
    assert!(
        screen.contains("Черновик готов"),
        "the result banner must not be lost:\n{screen}"
    );
    let rows = button_rows(&screen);
    assert_eq!(
        rows.first()
            .and_then(|row| row.first())
            .map(|(label, _)| label.as_str()),
        Some("Открыть"),
        "the banner must keep its own buttons over the menu:\n{screen}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_purchase_from_the_shopping_screen_keeps_the_list_with_a_banner() {
    let db = db().await;
    let long_title = "я".repeat(201);
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::shopping(&long_title)
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и длинная покупка").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("list"),
        "an invalid purchase must not replace the shopping list"
    );
    stand.bot.assert_screen_contains("Добавлено: Молоко");
    stand.bot.assert_screen_contains("Черновик готов");
    stand.bot.assert_has_button("Открыть");

    stand.bot.press("Открыть").await;
    stand
        .bot
        .assert_screen_contains("Название должно быть от 1 до 200");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_direct_add_limit_is_ten_parses_per_minute() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![]).await;

    stand.bot.press("Покупки").await;
    for n in 0..10 {
        stand.bot.text(&format!("покупка {n}")).await;
    }
    assert_eq!(stand.jobs().await, 10);

    stand.bot.text("одиннадцатая покупка").await;

    stand
        .bot
        .assert_screen_contains("Слишком много сообщений на разбор");
    stand.bot.assert_screen_contains("Покупки ·");
    assert_eq!(
        stand.jobs().await,
        10,
        "the eleventh job must not be queued"
    );
    assert_eq!(
        stand.ai.calls(),
        0,
        "the limit must be checked before the LLM"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_result_does_not_replace_a_screen_the_user_left() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("хлеб").await;
    stand.bot.press("Назад").await;
    stand.bot.assert_screen_contains("Покупки · 0");

    assert_eq!(stand.work().await, Pass::Drafted);

    stand
        .bot
        .assert_screen_contains("Добавлено в «Покупки»: Хлеб");
    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("menu"),
        "the user's screen must not be replaced"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_result_updates_the_card_of_the_same_draft() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![
            Ok(json!({"items": [support::llm::v4::task("Позвонить маме")]})),
            Ok(json!({"items": [
                support::llm::v4::shopping("Молоко"),
                support::llm::v4::task("Полить цветы")
            ]})),
        ],
    )
    .await;

    stand.capture("позвонить маме").await;
    stand.bot.text("/start").await;
    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и полить цветы").await;
    stand.bot.press("Назад").await;
    stand.bot.press("Открыть").await;
    assert_eq!(
        serde_json::from_str::<Value>(&stand.view_state().await).expect("view json")["t"],
        json!("draft")
    );

    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(state["t"], json!("draft"), "the draft card must stay open");
    stand.bot.assert_screen_contains("Полить цветы");
    assert!(
        !stand.bot.screen().contains("Черновик готов"),
        "the card of the same draft must be updated without a banner:\n{}",
        stand.bot.screen()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_result_replaces_its_own_processing_screen_with_the_card() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и позвонить маме").await;
    let job_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM capture_jobs WHERE chat_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("job");
    sqlx::query("UPDATE telegram_views SET state = $2 WHERE chat_id = $1")
        .bind(stand.bot.chat)
        .bind(json!({"t": "processing", "job_id": job_id}))
        .execute(&db.pool)
        .await
        .expect("processing view");

    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("draft"),
        "the own processing screen must be replaced by the card"
    );
    stand.bot.assert_screen_contains("Позвонить маме");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_result_does_not_replace_another_list() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и позвонить маме").await;
    stand.bot.press("Назад").await;
    stand.bot.press("Задачи").await;
    let before: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(before["t"], json!("list"));

    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(state["t"], json!("list"), "the task list must stay");
    assert_eq!(state["list_id"], before["list_id"]);
    stand
        .bot
        .assert_screen_contains("Добавлено в «Покупки»: Молоко");
    stand.bot.assert_screen_contains("Черновик готов");
    stand.bot.assert_has_button("Открыть");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_second_position_rolls_back_the_first() {
    let db = support::isolated_db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;

    sqlx::query(
        "CREATE FUNCTION fail_bread() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.title = 'Хлеб' THEN
                 RAISE EXCEPTION 'boom';
             END IF;
             RETURN NEW;
         END
         $$",
    )
    .execute(&db.pool)
    .await
    .expect("function");
    sqlx::query(
        "CREATE TRIGGER fail_bread BEFORE INSERT ON items
         FOR EACH ROW EXECUTE FUNCTION fail_bread()",
    )
    .execute(&db.pool)
    .await
    .expect("trigger");

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и хлеб").await;

    let result = stand.worker.run_once(stand.bot.now).await;
    assert!(
        result.is_err(),
        "the second insert must fail the transaction"
    );

    let saved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("items");
    assert_eq!(saved, 0, "the first position must be rolled back too");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_direct_parse_adds_the_positions_without_parsing() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Err(LlmError::Rejected(400))]).await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и хлеб").await;
    assert_eq!(stand.work().await, Pass::Dead);

    // Недеградируемая ошибка на экране покупок: текст делится без разбора,
    // а не показывается баннер ошибки.
    stand.bot.assert_screen_contains("Добавлено без разбора");
    stand.bot.assert_has_button("Отменить");
    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(state["t"], json!("list"), "the shopping list must stay");
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT i.title FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("items");
    assert_eq!(rows, vec!["молоко и хлеб".to_owned()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_job_with_an_exhausted_quota_splits_the_text() {
    let db = db().await;
    let mut stand = stand_with_quota(&db.pool, vec![], 0).await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко, хлеб").await;
    assert_eq!(stand.work().await, Pass::Dead);

    stand.bot.assert_screen_contains("Добавлено без разбора");
    assert_eq!(stand.ai.calls(), 0, "the quota must block the LLM");
    assert_eq!(stand.household_items().await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_job_with_an_open_circuit_splits_the_text() {
    let db = db().await;
    let mut stand = stand(&db.pool, Vec::new()).await;
    support::llm::open_primary(&stand.chain, stand.bot.now);

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко, хлеб").await;
    assert_eq!(stand.work().await, Pass::Dead);

    stand.bot.assert_screen_contains("Добавлено без разбора");
    assert_eq!(stand.ai.calls(), 0, "the open circuit must block the LLM");
    assert_eq!(stand.household_items().await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn too_many_items_on_a_direct_job_is_not_split_by_commas() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(too_many_items())]).await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко, хлеб, яйца").await;
    assert_eq!(stand.work().await, Pass::Dead);

    stand.bot.assert_screen_contains("Разделите его на части");
    assert_eq!(
        stand.household_items().await,
        0,
        "the text must not be split when the LLM asked to split it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_direct_split_is_limited_to_twenty_positions() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Err(LlmError::Rejected(400))]).await;
    let text: Vec<String> = (0..21).map(|number| format!("покупка {number}")).collect();

    stand.bot.press("Покупки").await;
    stand.bot.text(&text.join(", ")).await;
    assert_eq!(stand.work().await, Pass::Dead);

    stand
        .bot
        .assert_screen_contains("Слишком много позиций: не больше 20 за раз. Разделите текст");
    assert_eq!(stand.household_items().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_direct_split_reports_skipped_parts() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Err(LlmError::Rejected(400))]).await;
    let long = "я".repeat(201);

    stand.bot.press("Покупки").await;
    stand.bot.text(&format!("хлеб, {long}")).await;
    assert_eq!(stand.work().await, Pass::Dead);

    stand.bot.assert_screen_contains("Добавлено без разбора");
    stand
        .bot
        .assert_screen_contains("Не добавлено (слишком длинное название)");
    assert_eq!(stand.household_items().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_duplicate_is_not_saved_and_the_banner_offers_a_choice() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;
    seed_shopping_item(&db.pool, stand.bot.chat, "Молоко", 2.0, "л").await;

    stand.bot.press("Покупки").await;
    stand.bot.assert_screen_contains("Молоко · 2 л");
    stand.bot.text("молоко и хлеб").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    stand.bot.assert_screen_contains("Добавлено: Хлеб");
    stand.bot.assert_has_button("Увеличить до 3 л");
    stand.bot.assert_has_button("Добавить отдельно");
    stand.bot.assert_has_button("Отменить");

    let rows: Vec<(String, Option<f64>, Option<String>)> = sqlx::query_as(
        "SELECT i.title, i.quantity::float8, i.unit
         FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL
         ORDER BY i.title",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("items");
    assert_eq!(
        rows,
        vec![
            ("Молоко".to_owned(), Some(2.0), Some("л".to_owned())),
            ("Хлеб".to_owned(), Some(1.0), Some("шт".to_owned())),
        ],
        "the duplicate must not be saved without a choice"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_new_positions_are_offered_as_a_duplicate() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Хлеб"),
            support::llm::v4::with(support::llm::v4::shopping("Хлеб"), "quantity", json!(2))
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("хлеб и ещё хлеб").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    stand.bot.assert_screen_contains("Добавлено: Хлеб");
    stand.bot.assert_screen_contains("Уже в списке: «Хлеб»");
    stand.bot.assert_has_button("Увеличить до 3 шт");
    stand.bot.assert_has_button("Добавить отдельно");

    let rows: Vec<(String, Option<f64>)> = sqlx::query_as(
        "SELECT i.title, i.quantity::float8
         FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("items");
    assert_eq!(
        rows,
        vec![("Хлеб".to_owned(), Some(1.0))],
        "the second mention must wait for the duplicate choice, not merge silently"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn increasing_a_duplicate_updates_the_existing_position() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;
    seed_shopping_item(&db.pool, stand.bot.chat, "Молоко", 2.0, "л").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и хлеб").await;
    stand.work().await;
    stand.bot.press("Увеличить до 3 л").await;

    stand.bot.assert_screen_contains("Добавлено: Молоко · 3 л");
    let rows: Vec<(String, Option<f64>, Option<String>)> = sqlx::query_as(
        "SELECT i.title, i.quantity::float8, i.unit
         FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL
         ORDER BY i.title",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("items");
    assert_eq!(
        rows,
        vec![
            ("Молоко".to_owned(), Some(3.0), Some("л".to_owned())),
            ("Хлеб".to_owned(), Some(1.0), Some("шт".to_owned())),
        ],
        "increase must change the existing position, not add another"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adding_a_duplicate_separately_creates_a_second_position() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;
    seed_shopping_item(&db.pool, stand.bot.chat, "Молоко", 2.0, "л").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и хлеб").await;
    stand.work().await;
    stand.bot.press("Добавить отдельно").await;

    stand.bot.assert_screen_contains("Добавлено: Молоко · 1 шт");
    let rows: Vec<(String, Option<f64>, Option<String>)> = sqlx::query_as(
        "SELECT i.title, i.quantity::float8, i.unit
         FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL
         ORDER BY i.title, i.quantity",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("items");
    assert_eq!(
        rows,
        vec![
            ("Молоко".to_owned(), Some(1.0), Some("шт".to_owned())),
            ("Молоко".to_owned(), Some(2.0), Some("л".to_owned())),
            ("Хлеб".to_owned(), Some(1.0), Some("шт".to_owned())),
        ],
        "separate must create a second milk position"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_conflict_while_increasing_does_not_crash() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;
    let milk = seed_shopping_item(&db.pool, stand.bot.chat, "Молоко", 2.0, "л").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и хлеб").await;
    stand.work().await;
    sqlx::query("UPDATE items SET version = version + 1 WHERE id = $1")
        .bind(milk)
        .execute(&db.pool)
        .await
        .expect("bump version");

    stand.bot.press("Увеличить до 3 л").await;

    stand
        .bot
        .assert_screen_contains("Позиция изменилась, откройте список");
    let quantity: f64 = sqlx::query_scalar("SELECT quantity::float8 FROM items WHERE id = $1")
        .bind(milk)
        .fetch_one(&db.pool)
        .await
        .expect("quantity");
    assert_eq!(quantity, 2.0, "the stale increase must not be applied");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_conflict_keeps_the_waiting_draft_open_button() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;
    let milk = seed_shopping_item(&db.pool, stand.bot.chat, "Молоко", 2.0, "л").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и позвонить маме").await;
    assert_eq!(stand.work().await, Pass::Drafted);
    sqlx::query("UPDATE items SET version = version + 1 WHERE id = $1")
        .bind(milk)
        .execute(&db.pool)
        .await
        .expect("bump version");

    stand.bot.press("Увеличить до 3 л").await;

    stand
        .bot
        .assert_screen_contains("Позиция изменилась, откройте список");
    stand.bot.assert_has_button("Открыть");
    stand.bot.press("Открыть").await;
    stand.bot.assert_screen_contains("Позвонить маме");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn several_duplicates_are_offered_one_by_one() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::shopping("Хлеб"),
            support::llm::v4::shopping("Яйца")
        ]}))],
    )
    .await;
    seed_shopping_item(&db.pool, stand.bot.chat, "Молоко", 2.0, "л").await;
    seed_shopping_item(&db.pool, stand.bot.chat, "Яйца", 10.0, "шт").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко, хлеб и яйца").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    stand.bot.assert_screen_contains("Добавлено: Хлеб");
    stand.bot.assert_screen_contains("Уже в списке: «Молоко»");
    stand.bot.assert_has_button("Увеличить до 3 л");
    assert!(
        stand.bot.find_button("Увеличить до 11 шт").is_none(),
        "only the first duplicate must be offered:\n{}",
        stand.bot.screen()
    );

    stand.bot.press("Увеличить до 3 л").await;
    stand.bot.assert_screen_contains("Добавлено: Молоко · 3 л");
    stand.bot.assert_screen_contains("Уже в списке: «Яйца»");
    stand.bot.assert_has_button("Увеличить до 11 шт");

    stand.bot.press("Увеличить до 11 шт").await;
    stand.bot.assert_screen_contains("Добавлено: Яйца · 11 шт");

    let rows: Vec<(String, Option<f64>)> = sqlx::query_as(
        "SELECT i.title, i.quantity::float8
         FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.deleted_at IS NULL
         ORDER BY i.title",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("items");
    assert_eq!(
        rows,
        vec![
            ("Молоко".to_owned(), Some(3.0)),
            ("Хлеб".to_owned(), Some(1.0)),
            ("Яйца".to_owned(), Some(11.0)),
        ],
        "both duplicates must be resolved without losing either"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_duplicate_choice_keeps_the_waiting_draft_available() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;
    seed_shopping_item(&db.pool, stand.bot.chat, "Молоко", 2.0, "л").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и позвонить маме").await;
    assert_eq!(stand.work().await, Pass::Drafted);
    stand.bot.assert_screen_contains("Уже в списке: «Молоко»");
    stand.bot.assert_screen_contains("Черновик готов");

    stand.bot.press("Увеличить до 3 л").await;

    stand.bot.assert_screen_contains("Добавлено: Молоко · 3 л");
    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("list"),
        "a duplicate choice must not replace the shopping list"
    );

    // Ожидающий черновик не потерян: он доступен из меню.
    stand.bot.press("Назад").await;
    stand
        .bot
        .assert_screen_contains("📝 Ждёт подтверждения: 1 пункт");
    stand.bot.press("Открыть").await;
    stand.bot.assert_screen_contains("Позвонить маме");
    stand.bot.assert_has_button("Сохранить всё");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_increase_keeps_the_waiting_draft_open_button() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;
    seed_shopping_item(&db.pool, stand.bot.chat, "Молоко", 2.0, "л").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и позвонить маме").await;
    assert_eq!(stand.work().await, Pass::Drafted);
    stand.bot.assert_screen_contains("Черновик готов");

    stand.bot.press("Увеличить до 3 л").await;

    stand.bot.assert_screen_contains("Добавлено: Молоко · 3 л");
    stand.bot.assert_has_button("Открыть");
    stand.bot.press("Открыть").await;
    stand.bot.assert_screen_contains("Позвонить маме");
    stand.bot.assert_has_button("Сохранить всё");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_separate_duplicate_keeps_the_waiting_draft_open_button() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;
    seed_shopping_item(&db.pool, stand.bot.chat, "Молоко", 2.0, "л").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и позвонить маме").await;
    assert_eq!(stand.work().await, Pass::Drafted);
    stand.bot.assert_screen_contains("Черновик готов");

    stand.bot.press("Добавить отдельно").await;

    stand.bot.assert_screen_contains("Добавлено: Молоко · 1 шт");
    stand.bot.assert_has_button("Открыть");
    stand.bot.press("Открыть").await;
    stand.bot.assert_screen_contains("Позвонить маме");
    stand.bot.assert_has_button("Сохранить всё");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_open_button_has_its_own_banner_row() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::shopping("Яйца"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;
    seed_shopping_item(&db.pool, stand.bot.chat, "Молоко", 2.0, "л").await;
    seed_shopping_item(&db.pool, stand.bot.chat, "Яйца", 10.0, "шт").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко, яйца и позвонить маме").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    let rows = button_rows(&stand.bot.screen());
    let open = rows
        .iter()
        .find(|row| row.iter().any(|(label, _)| label == "Открыть"))
        .expect("open button row");
    assert_eq!(
        open.iter()
            .map(|(label, _)| label.as_str())
            .collect::<Vec<_>>(),
        vec!["Открыть"],
        "«Открыть» must be a separate row: {rows:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_duplicates_in_one_message_are_merged() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::shopping("Молоко")
        ]}))],
    )
    .await;
    let milk = seed_shopping_item(&db.pool, stand.bot.chat, "Молоко", 2.0, "л").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и молоко").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    stand.bot.assert_has_button("Увеличить до 4 л");
    assert!(
        stand.bot.find_button("Увеличить до 3 л").is_none(),
        "two mentions of the same item must be one choice:\n{}",
        stand.bot.screen()
    );
    stand.bot.press("Увеличить до 4 л").await;

    let quantity: f64 = sqlx::query_scalar("SELECT quantity::float8 FROM items WHERE id = $1")
        .bind(milk)
        .fetch_one(&db.pool)
        .await
        .expect("quantity");
    assert_eq!(quantity, 4.0);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.title = 'Молоко' AND i.deleted_at IS NULL",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("count");
    assert_eq!(count, 1);
}

async fn deleted_titles(pool: &PgPool, telegram_id: i64) -> Vec<(String, bool)> {
    sqlx::query_as(
        "SELECT i.title, i.deleted_at IS NOT NULL
         FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1
         ORDER BY i.title",
    )
    .bind(telegram_id)
    .fetch_all(pool)
    .await
    .expect("items")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_add_can_be_undone_within_ten_minutes() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::with(support::llm::v4::with(support::llm::v4::shopping("Молоко"), "quantity", json!(2)), "unit", json!("л")),
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;
    seed_shopping_item(&db.pool, stand.bot.chat, "Сахар", 1.0, "шт").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко 2 л и хлеб").await;
    assert_eq!(stand.work().await, Pass::Drafted);
    stand
        .bot
        .assert_screen_contains("Добавлено: Молоко · 2 л, Хлеб");
    stand.bot.assert_has_button("Отменить");

    stand.bot.press("Отменить").await;

    stand.bot.assert_screen_contains("Добавление отменено");
    assert_eq!(
        deleted_titles(&db.pool, stand.bot.chat).await,
        vec![
            ("Молоко".to_owned(), true),
            ("Сахар".to_owned(), false),
            ("Хлеб".to_owned(), true),
        ],
        "only the added positions are removed"
    );
    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(state["t"], json!("list"), "the list must stay on screen");
}

/// Стенд «карточка задачи поверх прямого добавления с черновиком»: разбор
/// кладёт покупку и задачу в покупки, а пользователь успевает открыть карточку
/// другой задачи. Проверку `Pass::Drafted` оставляют тесты.
async fn task_card_over_direct_add(pool: &PgPool) -> Stand {
    let mut stand = stand(
        pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::task("Позвонить маме")
        ]}))],
    )
    .await;
    seed_task_item(pool, stand.bot.chat, "Проверить почту").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и позвонить маме").await;
    // Пока идёт разбор, пользователь открыл карточку задачи.
    stand.bot.press("Назад").await;
    stand.bot.press("Задачи").await;
    stand.bot.press("Проверить почту").await;
    stand
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_over_a_task_card_keeps_the_card_and_offers_the_draft() {
    let db = db().await;
    let mut stand = task_card_over_direct_add(&db.pool).await;
    stand.bot.assert_screen_contains("Задачи › Проверить почту");

    assert_eq!(stand.work().await, Pass::Drafted);
    stand
        .bot
        .assert_screen_contains("Добавлено в «Покупки»: Молоко");
    stand.bot.assert_screen_contains("Черновик готов");
    stand.bot.assert_has_button("Открыть");
    stand.bot.assert_has_button("Отменить");

    stand.bot.press("Отменить").await;

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("item"),
        "the task card must stay on screen"
    );
    stand.bot.assert_screen_contains("Задачи › Проверить почту");
    stand.bot.assert_screen_contains("Добавление отменено");
    stand.bot.assert_has_button("Открыть");
    assert_eq!(
        deleted_titles(&db.pool, stand.bot.chat).await,
        vec![
            ("Молоко".to_owned(), true),
            ("Проверить почту".to_owned(), false),
        ],
        "only the added purchases are removed"
    );

    stand.bot.press("Открыть").await;
    stand.bot.assert_screen_contains("Позвонить маме");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_after_a_duplicate_choice_removes_the_created_position() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Молоко"),
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;
    seed_shopping_item(&db.pool, stand.bot.chat, "Молоко", 2.0, "л").await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко и хлеб").await;
    assert_eq!(stand.work().await, Pass::Drafted);
    stand.bot.assert_has_button("Отменить");

    stand.bot.press("Увеличить до 3 л").await;
    stand.bot.assert_screen_contains("Добавлено: Молоко · 3 л");
    stand.bot.assert_has_button("Отменить");

    stand.bot.press("Отменить").await;

    stand.bot.assert_screen_contains("Добавление отменено");
    assert_eq!(
        deleted_titles(&db.pool, stand.bot.chat).await,
        vec![("Молоко".to_owned(), false), ("Хлеб".to_owned(), true),],
        "undo must remove only the position created by this addition"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_after_ten_minutes_keeps_the_positions() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::with(support::llm::v4::with(support::llm::v4::shopping("Молоко"), "quantity", json!(2)), "unit", json!("л")),
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко 2 л и хлеб").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    stand.bot.advance(Duration::minutes(11));
    stand.bot.press("Отменить").await;

    stand.bot.assert_screen_contains("Время отмены истекло");
    assert_eq!(
        deleted_titles(&db.pool, stand.bot.chat).await,
        vec![("Молоко".to_owned(), false), ("Хлеб".to_owned(), false)],
        "an expired undo must not delete anything"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_undo_over_a_task_card_offers_the_draft() {
    let db = db().await;
    let mut stand = task_card_over_direct_add(&db.pool).await;

    assert_eq!(stand.work().await, Pass::Drafted);
    stand.bot.advance(Duration::minutes(11));
    stand.bot.press("Отменить").await;

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("item"),
        "the task card must stay on screen"
    );
    stand.bot.assert_screen_contains("Время отмены истекло");
    stand.bot.assert_has_button("Открыть");
    assert_eq!(
        deleted_titles(&db.pool, stand.bot.chat).await,
        vec![
            ("Молоко".to_owned(), false),
            ("Проверить почту".to_owned(), false),
        ],
        "an expired undo must not delete anything"
    );

    stand.bot.press("Открыть").await;
    stand.bot.assert_screen_contains("Позвонить маме");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayed_undo_token_is_not_applied_twice() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("хлеб").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    let data = stand.bot.find_button("Отменить").expect("undo button");
    let (message_id, _) = stand.bot.active();
    stand.bot.press_data(&data, message_id).await;
    stand.bot.assert_screen_contains("Добавление отменено");
    stand.bot.press_data(&data, message_id).await;

    assert!(
        stand
            .bot
            .fake
            .answers()
            .iter()
            .any(|(_, text, _)| text.as_deref() == Some("Это действие уже выполнено.")),
        "a one-shot token must report a replay"
    );
    assert_eq!(
        deleted_titles(&db.pool, stand.bot.chat).await,
        vec![("Хлеб".to_owned(), true)],
        "the replay must not resurrect the position"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stranger_cannot_undo_someone_elses_addition() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;
    let mut other = Harness::sharing(
        &db.pool,
        support::next_telegram_id(),
        stand.bot.fake.clone(),
    )
    .named("Mallory");

    stand.bot.press("Покупки").await;
    stand.bot.text("хлеб").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    let data = stand.bot.find_button("Отменить").expect("undo button");
    let (message_id, _) = stand.bot.active();
    other.press_data(&data, message_id).await;

    assert!(
        other.fake.answers().iter().any(|(_, text, alert)| *alert
            && text.as_deref() == Some("Эта кнопка предназначена другому пользователю.")),
        "a foreign token must be rejected"
    );
    assert_eq!(
        deleted_titles(&db.pool, stand.bot.chat).await,
        vec![("Хлеб".to_owned(), false)],
        "a stranger must not delete the author's positions"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_skips_a_position_deleted_by_hand() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::with(support::llm::v4::with(support::llm::v4::shopping("Молоко"), "quantity", json!(2)), "unit", json!("л")),
            support::llm::v4::shopping("Хлеб")
        ]}))],
    )
    .await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко 2 л и хлеб").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    sqlx::query(
        "UPDATE items i SET deleted_at = now()
         FROM users u
         WHERE i.household_id = u.household_id AND u.telegram_user_id = $1
           AND i.title = 'Молоко'",
    )
    .bind(stand.bot.chat)
    .execute(&db.pool)
    .await
    .expect("delete milk by hand");

    stand.bot.press("Отменить").await;

    stand.bot.assert_screen_contains("Добавление отменено");
    assert_eq!(
        deleted_titles(&db.pool, stand.bot.chat).await,
        vec![("Молоко".to_owned(), true), ("Хлеб".to_owned(), true)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_after_a_manual_delete_offers_the_draft() {
    let db = db().await;
    let mut stand = task_card_over_direct_add(&db.pool).await;

    assert_eq!(stand.work().await, Pass::Drafted);

    sqlx::query(
        "UPDATE items i SET deleted_at = now()
         FROM users u
         WHERE i.household_id = u.household_id AND u.telegram_user_id = $1
           AND i.title = 'Молоко'",
    )
    .bind(stand.bot.chat)
    .execute(&db.pool)
    .await
    .expect("delete milk by hand");

    stand.bot.press("Отменить").await;

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("item"),
        "the task card must stay on screen"
    );
    stand.bot.assert_screen_contains("Добавление уже отменено");
    stand.bot.assert_has_button("Открыть");

    stand.bot.press("Открыть").await;
    stand.bot.assert_screen_contains("Позвонить маме");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_text_appends_to_the_waiting_draft_from_the_worker() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![
            Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]})),
            Ok(json!({"items": [support::llm::v4::shopping("Молоко")]})),
        ],
    )
    .await;

    stand.capture("купить хлеб").await;
    stand.capture("купить молоко").await;

    let drafts: Vec<(uuid::Uuid, String, Vec<String>)> = sqlx::query_as(
        "SELECT id, raw_text, raw_parts FROM capture_drafts
         WHERE chat_id = $1 AND status = 'pending'
         ORDER BY created_at",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("drafts");
    assert_eq!(drafts.len(), 1, "both texts share the waiting draft");
    assert_eq!(drafts[0].1, "купить хлеб\nкупить молоко");
    assert_eq!(
        drafts[0].2,
        vec!["купить хлеб".to_owned(), "купить молоко".to_owned()]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_pending_draft_is_not_appended_to() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![
            Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]})),
            Ok(json!({"items": [support::llm::v4::shopping("Молоко")]})),
        ],
    )
    .await;

    stand.capture("купить хлеб").await;
    let old: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM capture_drafts WHERE chat_id = $1 AND status = 'pending'",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("old draft");
    // Граница строгая: черновик с expires_at == now уже не ожидающий.
    sqlx::query("UPDATE capture_drafts SET expires_at = $2 WHERE id = $1")
        .bind(old)
        .bind(stand.bot.now)
        .execute(&db.pool)
        .await
        .expect("expire draft");

    stand.capture("купить молоко").await;

    let drafts: Vec<(uuid::Uuid, String, Vec<String>)> = sqlx::query_as(
        "SELECT id, raw_text, raw_parts FROM capture_drafts
         WHERE chat_id = $1 AND status = 'pending'
         ORDER BY created_at",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("drafts");
    assert_eq!(drafts.len(), 2, "the new parse must create another draft");
    let old_row = drafts
        .iter()
        .find(|(id, _, _)| *id == old)
        .expect("expired draft");
    assert_eq!(old_row.1, "купить хлеб");
    assert_eq!(old_row.2, vec!["купить хлеб".to_owned()]);
    let new_row = drafts
        .iter()
        .find(|(id, _, _)| *id != old)
        .expect("new draft");
    assert_eq!(new_row.2, vec!["купить молоко".to_owned()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn appended_clarifications_stop_at_the_limit() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![
            Ok(support::llm::v4::response_with(
                vec![support::llm::v4::shopping("Хлеб")],
                json!([
                    {"item": 0, "topic": "list"},
                    {"item": 0, "topic": "date"},
                    {"item": 0, "topic": "time"}
                ]),
            )),
            Ok(support::llm::v4::response_with(
                vec![support::llm::v4::shopping("Молоко")],
                json!([
                    {"item": 0, "topic": "assignee"},
                    {"item": 0, "topic": "list"},
                    {"item": 0, "topic": "date"}
                ]),
            )),
        ],
    )
    .await;

    stand.capture("купить хлеб").await;
    stand.capture("купить молоко").await;

    let clarifications: Value = sqlx::query_scalar(
        "SELECT parsed->'clarifications' FROM capture_drafts
         WHERE chat_id = $1 AND status = 'pending'",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("clarifications");
    let clarifications = clarifications.as_array().expect("array");
    assert_eq!(
        clarifications.len(),
        3,
        "new questions over the limit must be dropped: {clarifications:?}"
    );
    assert_eq!(clarifications[0], json!({"item": 0, "topic": "list"}));
    assert_eq!(clarifications[1], json!({"item": 0, "topic": "date"}));
    assert_eq!(clarifications[2], json!({"item": 0, "topic": "time"}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_card_with_several_parts_matches_the_golden_snapshot() {
    const GOLDEN: &str = include_str!("../golden/draft_card_parts.html");

    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![
            Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]})),
            Ok(json!({"items": [support::llm::v4::shopping("Молоко")]})),
            Ok(json!({"items": [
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
                )
            ]})),
        ],
    )
    .await;
    stand
        .bot
        .set_now("2027-03-15T10:00:00Z".parse().expect("time"));

    stand.capture("купить хлеб").await;
    stand.capture("купить молоко").await;
    stand.capture("маникюр завтра с 14 до 15:30").await;

    assert_eq!(
        normalize_callback_data(&stand.bot.screen()),
        GOLDEN.trim_end()
    );
}

fn normalize_callback_data(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = 0;
    while let Some(start) = html[rest..].find("data=\"") {
        let value_start = rest + start + "data=\"".len();
        out.push_str(&html[rest..value_start]);
        out.push_str("TOKEN");
        let value_end = value_start
            + html[value_start..]
                .find('"')
                .expect("callback data must be quoted");
        rest = value_end;
    }
    out.push_str(&html[rest..]);
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn appended_parts_are_quoted_separately_in_the_order_they_were_sent() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![
            Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]})),
            Ok(json!({"items": [support::llm::v4::shopping("Молоко")]})),
        ],
    )
    .await;

    stand.capture("купить хлеб").await;
    stand.capture("купить молоко").await;

    let html = stand.bot.screen();
    let bread = html
        .find("<blockquote>купить хлеб</blockquote>")
        .unwrap_or_else(|| panic!("the first part must be quoted:\n{html}"));
    let milk = html
        .find("<blockquote>купить молоко</blockquote>")
        .unwrap_or_else(|| panic!("the second part must be quoted:\n{html}"));
    assert!(bread < milk, "the quotes must keep the order:\n{html}");
    assert_eq!(
        html.matches("<blockquote").count(),
        2,
        "each appended part needs its own quote:\n{html}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_draft_without_parts_quotes_the_joined_text_once() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]}))],
    )
    .await;

    stand.capture("старый текст").await;
    sqlx::query("UPDATE capture_drafts SET raw_parts = '{}' WHERE chat_id = $1")
        .bind(stand.bot.chat)
        .execute(&db.pool)
        .await
        .expect("clear parts");

    stand.bot.press("Изменить 1").await;
    stand.bot.press("Отмена").await;

    let html = stand.bot.screen();
    assert!(
        html.contains("<blockquote>старый текст</blockquote>"),
        "an old draft must fall back to raw_text:\n{html}"
    );
    assert_eq!(html.matches("<blockquote").count(), 1, "{html}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_part_survives_removing_and_editing_and_is_escaped() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![
            Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]})),
            Ok(json!({"items": [support::llm::v4::shopping("Молоко")]})),
        ],
    )
    .await;

    stand.capture("купить <b>хлеб</b>").await;
    stand.capture("купить & молоко").await;

    stand.bot.press("Удалить 1").await;
    let after_remove = stand.bot.screen();
    assert!(
        after_remove.contains("<blockquote>купить &lt;b&gt;хлеб&lt;/b&gt;</blockquote>"),
        "the removed item must not remove its part:\n{after_remove}"
    );
    assert!(
        after_remove.contains("<blockquote>купить &amp; молоко</blockquote>"),
        "the second part must stay escaped:\n{after_remove}"
    );
    assert!(!after_remove.contains("<b>хлеб</b>"), "{after_remove}");

    stand.bot.press("Изменить 1").await;
    stand.bot.press("Отмена").await;
    let after_edit = stand.bot.screen();
    assert_eq!(
        after_edit.matches("<blockquote").count(),
        2,
        "quoting must survive the editor round-trip:\n{after_edit}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn twenty_max_length_parts_still_fit_the_message_limit() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]}))],
    )
    .await;

    stand.capture("купить хлеб").await;
    let parts: Vec<String> = (0..20).map(|_| "я".repeat(2_000)).collect();
    sqlx::query("UPDATE capture_drafts SET raw_parts = $2 WHERE chat_id = $1")
        .bind(stand.bot.chat)
        .bind(&parts)
        .execute(&db.pool)
        .await
        .expect("replace parts");

    stand.bot.press("Изменить 1").await;
    stand.bot.press("Отмена").await;

    let html = stand.bot.screen();
    assert_eq!(
        html.matches("<blockquote").count(),
        20,
        "every part must still be a separate quote"
    );
    assert!(
        html.chars().count() <= 4_096,
        "the card must fit the Telegram message limit, got {}:\n{html}",
        html.chars().count()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn newline_heavy_parts_still_fit_the_message_limit() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]}))],
    )
    .await;

    stand.capture("купить хлеб").await;
    // 285 переводов строки в каждой части: HTML рендерит их как <br/>.
    let parts: Vec<String> = (0..20).map(|_| "молоко\n".repeat(285)).collect();
    sqlx::query("UPDATE capture_drafts SET raw_parts = $2 WHERE chat_id = $1")
        .bind(stand.bot.chat)
        .bind(&parts)
        .execute(&db.pool)
        .await
        .expect("replace parts");

    stand.bot.press("Изменить 1").await;
    stand.bot.press("Отмена").await;

    let html = stand.bot.screen();
    assert_eq!(html.matches("<blockquote").count(), 20);
    assert!(
        html.chars().count() <= 4_096,
        "newlines must count as <br/> in the budget, got {}:\n{html}",
        html.chars().count()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draft_card_with_a_long_banner_still_fits_the_message_limit() {
    fn visible_text_len(html: &str) -> usize {
        let mut in_tag = false;
        let mut len = 0;
        for ch in html.chars() {
            match ch {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ if !in_tag => len += 1,
                _ => {}
            }
        }
        len
    }

    let db = db().await;
    let mut items: Vec<Value> = (0..19)
        .map(|number| support::llm::v4::shopping(&format!("Покупка {number} {}", "я".repeat(70))))
        .collect();
    items.push(support::llm::v4::task("Позвонить маме"));
    let mut stand = stand(&db.pool, vec![Ok(json!({"items": items}))]).await;

    stand.bot.press("Покупки").await;
    stand.bot.text(&"я".repeat(2_000)).await;
    assert_eq!(stand.work().await, Pass::Drafted);

    // На Screen::List с SHOPPING_PAGE_SIZE = 16 действуют лимиты RichMessage:
    // HTML-теги кнопок не входят в текстовый лимит, проверяем видимый текст.
    let html = stand.bot.screen();
    assert!(html.contains("Черновик"), "{html}");
    assert!(
        html.contains("Добавлено:"),
        "the banner must be visible:\n{html}"
    );
    assert!(
        visible_text_len(&html) <= 4_096,
        "visible text of the shopping list with a long banner must fit RichMessage limits, got {}:\n{html}",
        visible_text_len(&html)
    );

    // Сама карточка Screen::Draft укладывается в жёсткий бюджет 4096 символов HTML.
    stand.bot.press("Открыть").await;
    let draft_html = stand.bot.screen();
    assert!(draft_html.contains("Позвонить маме"), "{draft_html}");
    assert!(
        draft_html.chars().count() <= 4_096,
        "the draft card must fit the 4096-char HTML budget, got {}:\n{draft_html}",
        draft_html.chars().count()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_items_and_parts_never_render_empty_quotes() {
    let db = db().await;
    let items: Vec<Value> = (0..20)
        .map(|number| support::llm::v4::shopping(&format!("Покупка {number} {}", "я".repeat(180))))
        .collect();
    let mut stand = stand(&db.pool, vec![Ok(support::llm::v4::response(items))]).await;

    stand.capture("двадцать длинных покупок").await;
    let parts: Vec<String> = (0..20).map(|_| "я".repeat(2_000)).collect();
    sqlx::query("UPDATE capture_drafts SET raw_parts = $2 WHERE chat_id = $1")
        .bind(stand.bot.chat)
        .bind(&parts)
        .execute(&db.pool)
        .await
        .expect("replace parts");

    stand.bot.text("/start").await;
    stand.bot.press("Открыть").await;

    let html = stand.bot.screen();
    assert!(
        !html.contains("<blockquote></blockquote>"),
        "a zero quote budget must not leave empty quotes:\n{html}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_draft_does_not_replace_the_list_the_user_opened() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;
    let text = "позвонить маме и купить молоко";

    stand.bot.text(text).await;
    stand.bot.press("Назад").await;
    stand.bot.press("Задачи").await;

    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("list"),
        "the task list must stay on screen"
    );
    assert!(
        !state.to_string().contains("Черновик готов"),
        "the banner must not be stored in telegram_views: {state}"
    );
    stand.bot.assert_screen_contains("Черновик готов");
    stand.bot.assert_has_button("Открыть");

    stand.bot.press("Открыть").await;
    stand.bot.assert_screen_contains("Разобрал: 2 позиции");
    stand.bot.assert_screen_contains("<blockquote>");
    stand.bot.assert_screen_contains(text);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parse_error_after_leaving_the_screen_stays_a_banner() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Err(LlmError::Rejected(400))]).await;
    let text = "позвонить маме";

    stand.bot.text(text).await;
    stand.bot.press("Назад").await;
    stand.bot.press("Задачи").await;

    assert_eq!(stand.work().await, Pass::Dead);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("list"),
        "a parse error must not replace the list"
    );
    stand.bot.assert_screen_contains("Не получилось разобрать");
    assert!(
        !stand.bot.screen().contains("Название:"),
        "the manual editor must not replace the list:\n{}",
        stand.bot.screen()
    );
    stand.bot.assert_has_button("Ввести вручную");

    stand.bot.press("Ввести вручную").await;
    stand.bot.assert_screen_contains("Название: позвонить маме");
    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(
        state["t"],
        json!("editor"),
        "the manual entry button must open the editor with the source text"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_entry_token_is_one_shot() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Err(LlmError::Rejected(400))]).await;

    stand.bot.text("позвонить маме").await;
    stand.bot.press("Назад").await;
    stand.bot.press("Задачи").await;
    assert_eq!(stand.work().await, Pass::Dead);

    let data = stand
        .bot
        .find_button("Ввести вручную")
        .expect("manual entry button");
    let (message_id, _) = stand.bot.active();
    stand.bot.press_data(&data, message_id).await;
    stand.bot.assert_screen_contains("Название: позвонить маме");

    stand.bot.press_data(&data, message_id).await;
    assert!(
        stand
            .bot
            .fake
            .answers()
            .iter()
            .any(|(_, text, _)| text.as_deref() == Some("Это действие уже выполнено.")),
        "a replayed manual entry token must report a replay"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_no_items_error_keeps_the_source_text_in_a_button() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(json!({"items": []}))]).await;

    stand.bot.press("Покупки").await;
    stand.bot.text("молоко").await;
    assert_eq!(stand.work().await, Pass::Dead);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(state["t"], json!("list"), "the shopping list must stay");
    stand.bot.assert_screen_contains("Не нашёл в сообщении");
    stand.bot.assert_has_button("Ввести вручную");

    stand.bot.press("Ввести вручную").await;
    stand.bot.assert_screen_contains("Название: молоко");
    // Прямое добавление не открывает редактор покупки в деградации, поэтому
    // кнопка ведёт в общий ручной редактор задачи.
    stand.bot.assert_screen_contains("Список: Задачи");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_on_its_processing_screen_becomes_the_card() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;

    stand.bot.text("позвонить маме и купить молоко").await;
    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(state["t"], json!("draft"));
    stand.bot.assert_screen_contains("Разобрал: 2 позиции");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_append_updates_the_card_the_user_is_looking_at() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![
            Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]})),
            Ok(json!({"items": [support::llm::v4::shopping("Молоко")]})),
        ],
    )
    .await;

    stand.capture("купить хлеб").await;

    stand.bot.text("купить молоко").await;
    // Пользователь вернулся к карточке через меню, пока второй разбор идёт.
    stand.bot.press("Назад").await;
    stand
        .bot
        .assert_screen_contains("📝 Ждёт подтверждения: 1 пункт");
    stand.bot.press("Открыть").await;
    stand.bot.assert_screen_contains("Разобрал: 1 позиция");

    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(state["t"], json!("draft"));
    stand.bot.assert_screen_contains("Разобрал: 2 позиции");
    assert_eq!(stand.bot.screen().matches("<blockquote").count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_result_leaves_an_unsaved_editor_open_with_a_banner() {
    let db = db().await;
    let mut stand = stand(&db.pool, vec![Ok(two_items())]).await;

    stand.bot.text("позвонить маме и купить молоко").await;
    stand.bot.press("Назад").await;
    stand.bot.press("Добавить").await;
    stand.bot.text("Несохранённая задача").await;
    stand.bot.assert_screen_contains("Несохранённая задача");

    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(state["t"], json!("editor"), "the editor must stay open");
    stand.bot.assert_screen_contains("Несохранённая задача");
    stand.bot.assert_screen_contains("Черновик готов");
    stand.bot.assert_has_button("Открыть");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_processing_screen_of_another_job_is_not_this_job() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![
            Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]})),
            Ok(json!({"items": [support::llm::v4::shopping("Молоко")]})),
        ],
    )
    .await;

    stand.bot.text("купить хлеб").await;
    stand.bot.text("купить молоко").await;
    let jobs: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM capture_jobs WHERE chat_id = $1 ORDER BY created_at, id",
    )
    .bind(stand.bot.chat)
    .fetch_all(&db.pool)
    .await
    .expect("jobs");
    assert_eq!(jobs.len(), 2);

    assert_eq!(stand.work().await, Pass::Drafted);

    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(state["t"], json!("processing"));
    assert_eq!(state["job_id"], json!(jobs[1]), "the newer job stays");
    stand.bot.assert_screen_contains("Черновик готов");

    assert_eq!(stand.work().await, Pass::Drafted);
    let state: Value = serde_json::from_str(&stand.view_state().await).expect("view json");
    assert_eq!(state["t"], json!("draft"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_menu_shows_the_waiting_draft_and_opens_it() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::shopping("Хлеб"),
            support::llm::v4::shopping("Молоко")
        ]}))],
    )
    .await;
    let text = "купить хлеб и молоко";

    stand.capture(text).await;
    stand.bot.text("/start").await;

    stand
        .bot
        .assert_screen_contains("📝 Ждёт подтверждения: 2 пункта");
    stand.bot.assert_has_button("Открыть");

    stand.bot.press("Открыть").await;
    stand.bot.assert_screen_contains("Разобрал: 2 позиции");
    stand.bot.assert_screen_contains(text);

    stand.bot.text("/start").await;
    stand.bot.press("Настройки").await;
    stand.bot.press("Назад").await;
    stand
        .bot
        .assert_screen_contains("📝 Ждёт подтверждения: 2 пункта");

    stand.bot.press("Открыть").await;
    stand.bot.press("Сохранить всё").await;
    stand.bot.press("Назад").await;
    assert!(
        !stand.bot.screen().contains("Ждёт подтверждения"),
        "a saved draft must leave the menu:\n{}",
        stand.bot.screen()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_corrupted_draft_content_does_not_break_the_menu() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]}))],
    )
    .await;

    stand.capture("купить хлеб").await;
    sqlx::query("UPDATE capture_drafts SET parsed = $2 WHERE chat_id = $1")
        .bind(stand.bot.chat)
        .bind(json!({"items": {"not": "an array"}}))
        .execute(&db.pool)
        .await
        .expect("corrupt parsed");

    stand.bot.text("/start").await;

    stand
        .bot
        .assert_screen_contains("📝 Ждёт подтверждения: 0 пунктов");
    stand.bot.assert_has_button("Открыть");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_the_draft_removes_the_menu_line() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]}))],
    )
    .await;

    stand.capture("купить хлеб").await;
    stand.bot.press("Отмена").await;
    stand.bot.assert_screen_contains("📋 Задачи ·");
    assert!(
        !stand.bot.screen().contains("Ждёт подтверждения"),
        "a cancelled draft must leave the menu:\n{}",
        stand.bot.screen()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_draft_removes_the_menu_line() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [support::llm::v4::shopping("Хлеб")]}))],
    )
    .await;

    stand.capture("купить хлеб").await;
    stand.bot.text("/start").await;
    stand.bot.advance(Duration::minutes(16));
    stand.bot.press("Настройки").await;
    stand.bot.press("Назад").await;

    assert!(
        !stand.bot.screen().contains("Ждёт подтверждения"),
        "an expired draft must leave the menu:\n{}",
        stand.bot.screen()
    );
}

/// Карточка с уточнением исполнителя от модели: подсказки валидатора нет.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_assignee_question_offers_members_and_assigns_without_llm() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(support::llm::v4::response_with(
            vec![support::llm::v4::task("Купить торт")],
            json!([{"item": 0, "topic": "assignee"}]),
        ))],
    )
    .await;
    let household = household_id(&db.pool, stand.bot.chat).await;
    rename_member(&db.pool, stand.bot.chat, "Алексей", "alex_a").await;
    let chosen = add_member(&db.pool, household, "Алексей", "alex_b").await;

    stand.capture("купить торт для Алексея").await;

    stand.bot.assert_screen_contains("Какой исполнитель");
    stand.bot.assert_has_button("alex_a");
    stand.bot.assert_has_button("alex_b");
    assert!(
        !stand.bot.screen().contains("Исполнитель:"),
        "the item must not be assigned before the choice:\n{}",
        stand.bot.screen()
    );
    let calls = stand.ai.calls();
    assert_eq!(calls, 1);

    stand.bot.press("alex_b").await;
    assert_eq!(stand.ai.calls(), calls, "the answer must not call the LLM");
    assert!(!stand.bot.screen().contains("Какой исполнитель"));
    stand.bot.assert_screen_contains("Исполнитель: Алексей");

    stand.bot.press("Сохранить всё").await;
    let assignee: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT i.assignee_user_id FROM items i JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.title = 'Купить торт'",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("assignee");
    assert_eq!(assignee, Some(chosen), "the choice must assign the item");
}

// ---------------------------------------------------------------
// Событие без начала
// ---------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_without_a_start_asks_for_a_date_and_tomorrow_closes_it() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(support::llm::v4::response_with(
            vec![support::llm::v4::event("Маникюр")],
            json!([{"item": 0, "topic": "date"}]),
        ))],
    )
    .await;
    let today = Utc::now()
        .with_timezone(&chrono_tz::Europe::Moscow)
        .date_naive();

    stand.capture("маникюр").await;

    stand.bot.assert_screen_contains("Уточните срок");
    stand.bot.assert_has_button("Сегодня");
    stand.bot.assert_has_button("Завтра");
    stand.bot.assert_has_button("Выбрать дату");
    assert_eq!(stand.ai.calls(), 1);

    stand.bot.press("Завтра").await;

    assert!(!stand.bot.screen().contains("Уточните срок"));
    assert_eq!(stand.ai.calls(), 1, "the answer must not call the LLM");
    stand.bot.press("Сохранить всё").await;

    let (kind, due_date): (String, Option<chrono::NaiveDate>) = sqlx::query_as(
        "SELECT l.kind::text, i.due_date
         FROM items i JOIN lists l ON l.id = i.list_id
         WHERE i.household_id = $1 AND i.title = 'Маникюр'",
    )
    .bind(household_id(&db.pool, stand.bot.chat).await)
    .fetch_one(&db.pool)
    .await
    .expect("saved event");
    assert_eq!(kind, "events");
    assert_eq!(due_date, Some(today + Duration::days(1)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_without_a_start_can_take_a_date_from_the_date_screen() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(support::llm::v4::response_with(
            vec![support::llm::v4::event("Маникюр")],
            json!([{"item": 0, "topic": "date"}]),
        ))],
    )
    .await;
    let today = Utc::now()
        .with_timezone(&chrono_tz::Europe::Moscow)
        .date_naive();

    stand.capture("маникюр").await;
    stand.bot.press("Выбрать дату").await;

    stand.bot.assert_screen_contains("Когда начало?");
    stand.bot.text("завтра").await;

    stand.bot.assert_screen_contains("Маникюр");
    assert!(!stand.bot.screen().contains("Уточните срок"));
    assert_eq!(stand.ai.calls(), 1, "the date screen must not call the LLM");

    stand.bot.press("Сохранить всё").await;
    let due_date: Option<chrono::NaiveDate> = sqlx::query_scalar(
        "SELECT due_date FROM items
         WHERE household_id = $1 AND title = 'Маникюр'",
    )
    .bind(household_id(&db.pool, stand.bot.chat).await)
    .fetch_one(&db.pool)
    .await
    .expect("saved event");
    assert_eq!(due_date, Some(today + Duration::days(1)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_past_year_date_offers_the_date_buttons_without_fixing_it() {
    let db = db().await;
    let past = (Utc::now()
        .with_timezone(&chrono_tz::Europe::Moscow)
        .date_naive()
        - Duration::days(400))
    .format("%Y-%m-%d")
    .to_string();
    let mut stand = stand(
        &db.pool,
        vec![Ok(json!({"items": [
            support::llm::v4::with(
                support::llm::v4::task("Оплатить счёт"),
                "date",
                support::llm::v4::date_ymd(&past),
            )
        ]}))],
    )
    .await;

    stand.capture("оплатить счёт в прошлом году").await;

    stand.bot.assert_screen_contains("Уточните срок");
    stand.bot.assert_has_button("Сегодня");
    stand.bot.assert_has_button("Завтра");
    stand.bot.assert_has_button("Выбрать дату");

    let stored: String = sqlx::query_scalar(
        "SELECT parsed->'items'->0->>'due_date' FROM capture_drafts WHERE chat_id = $1",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("stored due date");
    assert_eq!(stored, past, "the server must not silently move the date");
    assert_eq!(stand.ai.calls(), 1);
}

// ---------------------------------------------------------------
// Список и время
// ---------------------------------------------------------------

async fn second_tasks_list(stand: &Stand, name: &str) -> uuid::Uuid {
    add_tasks_list(&stand.bot.pool, stand.bot.chat, name).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_question_offers_lists_of_the_item_kind_and_changes_the_list() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(support::llm::v4::response_with(
            vec![support::llm::v4::task("Покрасить забор")],
            json!([{"item": 0, "topic": "list"}]),
        ))],
    )
    .await;
    let work = second_tasks_list(&stand, "Работа").await;

    stand.capture("покрасить забор").await;

    stand.bot.assert_screen_contains("В какой список");
    stand.bot.assert_has_button("Работа");
    stand.bot.assert_has_button("Задачи");
    assert_eq!(stand.ai.calls(), 1);

    stand.bot.press("Работа").await;

    assert!(!stand.bot.screen().contains("В какой список"));
    stand.bot.assert_screen_contains("Список: Работа");
    assert_eq!(stand.ai.calls(), 1);

    stand.bot.press("Сохранить всё").await;
    let saved: uuid::Uuid = sqlx::query_scalar(
        "SELECT i.list_id FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.title = 'Покрасить забор'",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("saved task");
    assert_eq!(saved, work);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_day_closes_the_time_question() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(support::llm::v4::response_with(
            vec![support::llm::v4::with(
                support::llm::v4::task("Позвонить маме"),
                "date",
                support::llm::v4::date_ymd(&date_in_days(1)),
            )],
            json!([{"item": 0, "topic": "time"}]),
        ))],
    )
    .await;

    stand.capture("завтра позвонить маме").await;

    stand.bot.assert_screen_contains("Во сколько");
    stand.bot.assert_has_button("Весь день");
    stand.bot.assert_has_button("Ввести время");

    stand.bot.press("Весь день").await;

    assert!(!stand.bot.screen().contains("Во сколько"));
    assert_eq!(stand.ai.calls(), 1);
    stand.bot.press("Сохранить всё").await;

    let (due_date, due_at): (Option<chrono::NaiveDate>, Option<chrono::DateTime<Utc>>) =
        sqlx::query_as(
            "SELECT i.due_date, i.due_at FROM items i
             JOIN users u ON u.household_id = i.household_id
             WHERE u.telegram_user_id = $1 AND i.title = 'Позвонить маме'",
        )
        .bind(stand.bot.chat)
        .fetch_one(&db.pool)
        .await
        .expect("saved task");
    assert_eq!(
        due_date.map(|date| date.format("%Y-%m-%d").to_string()),
        Some(date_in_days(1))
    );
    assert_eq!(due_at, None, "all-day means no time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_time_question_takes_text_and_rejects_a_bad_format() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(support::llm::v4::response_with(
            vec![support::llm::v4::with(
                support::llm::v4::task("Позвонить маме"),
                "date",
                support::llm::v4::date_ymd(&date_in_days(1)),
            )],
            json!([{"item": 0, "topic": "time"}]),
        ))],
    )
    .await;

    stand.capture("завтра позвонить маме").await;
    stand.bot.press("Ввести время").await;

    stand.bot.assert_screen_contains("HH:MM");
    stand.bot.text("после обеда").await;
    stand
        .bot
        .assert_screen_contains("Введите время в формате HH:MM");
    assert_eq!(stand.ai.calls(), 1, "a bad time must not call the LLM");

    stand.bot.text("18:00").await;

    stand.bot.assert_screen_contains("Позвонить маме");
    assert!(!stand.bot.screen().contains("Во сколько"));
    stand.bot.press("Сохранить всё").await;

    let due_at: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
        "SELECT i.due_at FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.title = 'Позвонить маме'",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("saved task");
    let local = due_at
        .expect("time is set")
        .with_timezone(&chrono_tz::Europe::Moscow);
    assert_eq!(local.format("%H:%M").to_string(), "18:00");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_validator_question_comes_before_a_model_clarification() {
    let db = db().await;
    let past = date_in_days(-2);
    let mut stand = stand(
        &db.pool,
        vec![Ok(support::llm::v4::response_with(
            vec![support::llm::v4::with(
                support::llm::v4::task("Оплатить счёт"),
                "date",
                support::llm::v4::date_ymd(&past),
            )],
            json!([{"item": 0, "topic": "list"}]),
        ))],
    )
    .await;
    let work = second_tasks_list(&stand, "Работа").await;

    stand.capture("оплатить счёт позавчера").await;

    stand.bot.assert_screen_contains("Уточните срок");
    assert!(
        !stand.bot.screen().contains("В какой список"),
        "the validator question goes first:\n{}",
        stand.bot.screen()
    );

    stand.bot.press("Сегодня").await;

    stand.bot.assert_screen_contains("В какой список");
    stand.bot.press("Работа").await;
    stand.bot.assert_screen_contains("Список: Работа");
    stand.bot.press("Сохранить всё").await;

    let saved: uuid::Uuid = sqlx::query_scalar(
        "SELECT i.list_id FROM items i
         JOIN users u ON u.household_id = i.household_id
         WHERE u.telegram_user_id = $1 AND i.title = 'Оплатить счёт'",
    )
    .bind(stand.bot.chat)
    .fetch_one(&db.pool)
    .await
    .expect("saved task");
    assert_eq!(saved, work);
    assert_eq!(stand.ai.calls(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn choosing_a_date_keeps_the_time_the_model_named() {
    let db = db().await;
    // Неверное выражение даты оставляет названное время без даты: выбор даты
    // должен сохранить время, а не превратить событие в вседневное.
    let answer = json!({"items": [
        support::llm::v4::with(
            support::llm::v4::with(
                support::llm::v4::event("Маникюр"),
                "date",
                support::llm::v4::date(31, 2, 0),
            ),
            "time",
            json!("14:00"),
        )
    ]});
    let mut stand = stand(&db.pool, vec![Ok(answer)]).await;
    let today = Utc::now()
        .with_timezone(&chrono_tz::Europe::Moscow)
        .date_naive();

    stand.capture("маникюр 31 февраля в 14:00").await;
    stand.bot.assert_screen_contains("Уточните срок");
    stand.bot.press("Выбрать дату").await;
    stand.bot.text("завтра").await;

    assert!(!stand.bot.screen().contains("Уточните срок"));
    stand.bot.press("Сохранить всё").await;

    let due_at: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
        "SELECT due_at FROM items
         WHERE household_id = $1 AND title = 'Маникюр'",
    )
    .bind(household_id(&db.pool, stand.bot.chat).await)
    .fetch_one(&db.pool)
    .await
    .expect("saved event");
    let local = due_at
        .expect("the date screen must keep the named time")
        .with_timezone(&chrono_tz::Europe::Moscow);
    assert_eq!(local.format("%H:%M").to_string(), "14:00");
    assert_eq!(
        local.date_naive(),
        today + Duration::days(1),
        "the chosen date is used"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_time_question_without_a_date_is_not_offered() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(support::llm::v4::response_with(
            vec![support::llm::v4::task("Позвонить маме")],
            json!([{"item": 0, "topic": "time"}]),
        ))],
    )
    .await;

    stand.capture("позвонить маме").await;

    assert!(
        !stand.bot.screen().contains("Во сколько"),
        "time without a date cannot be answered:\n{}",
        stand.bot.screen()
    );
    stand.bot.assert_has_button("Сохранить всё");
    stand.bot.press("Сохранить всё").await;
    assert_eq!(stand.household_items().await, 1);
    assert_eq!(stand.ai.calls(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_draft_closes_the_time_form() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(support::llm::v4::response_with(
            vec![support::llm::v4::with(
                support::llm::v4::task("Позвонить маме"),
                "date",
                support::llm::v4::date_ymd(&date_in_days(1)),
            )],
            json!([{"item": 0, "topic": "time"}]),
        ))],
    )
    .await;

    stand.capture("завтра позвонить маме").await;
    stand.bot.press("Ввести время").await;
    stand.bot.assert_screen_contains("HH:MM");

    sqlx::query(
        "UPDATE capture_drafts SET expires_at = now() - interval '1 minute' WHERE chat_id = $1",
    )
    .bind(stand.bot.chat)
    .execute(&db.pool)
    .await
    .expect("expire draft");

    stand.bot.text("18:00").await;

    stand.bot.assert_screen_contains("Черновик устарел");
    assert!(
        !stand.bot.screen().contains("HH:MM"),
        "the form must be closed after a rejected answer:\n{}",
        stand.bot.screen()
    );

    // Следующий текст снова уходит в разбор, а не в форму времени.
    let calls = stand.ai.calls();
    stand.bot.text("купить молоко").await;
    assert_eq!(stand.jobs().await, 2);
    assert_eq!(stand.ai.calls(), calls, "the new text waits for the worker");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft_item_editor_hides_reminder_button() {
    let db = db().await;
    let mut stand = stand(
        &db.pool,
        vec![Ok(
            json!({"items": [support::llm::v4::task("Позвонить маме")]}),
        )],
    )
    .await;

    stand.capture("позвонить маме").await;
    stand.bot.press("Изменить").await;
    stand.bot.assert_screen_contains("Позвонить маме");
    assert!(
        stand.bot.find_button("🔔 Напоминания").is_none(),
        "DraftItem editor must hide the reminder button:\n{}",
        stand.bot.screen()
    );
    assert!(
        !stand.bot.screen().contains("Напоминания:"),
        "DraftItem editor must hide the reminder summary line:\n{}",
        stand.bot.screen()
    );
}
