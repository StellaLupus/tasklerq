//! Outbox: порядок, лимиты, `429`, повторы, замена сообщений и дедупликация.

mod support;

use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, Utc};
use sqlx::{Acquire, PgPool};
use support::telegram::{Call, FakeTelegram};
use support::{db, next_telegram_id};
use tasklerq::telegram::api::TelegramError;
use tasklerq::telegram::outbox::{self, MAX_ATTEMPTS, OutboxWorker, Outgoing, Placement};
use tasklerq::telegram::views;

struct Rig {
    pool: PgPool,
    fake: std::sync::Arc<FakeTelegram>,
    worker: OutboxWorker,
    chat: i64,
    clock: Instant,
    now: DateTime<Utc>,
}

impl Rig {
    fn new(pool: &PgPool) -> Self {
        let chat = next_telegram_id();
        let fake = FakeTelegram::new();
        Self {
            pool: pool.clone(),
            fake: fake.clone(),
            worker: OutboxWorker::new(pool.clone(), fake).only_chat(chat),
            chat,
            clock: Instant::now(),
            now: Utc::now(),
        }
    }

    async fn screen(&self, html: &str) -> i64 {
        self.screen_with(html, Placement::Visible).await
    }

    async fn screen_with(&self, html: &str, placement: Placement) -> i64 {
        let mut conn = self.pool.acquire().await.expect("conn");
        outbox::enqueue_screen(
            &mut conn,
            self.chat,
            "menu",
            &serde_json::json!({}),
            html.into(),
            placement,
            self.now,
        )
        .await
        .expect("enqueue")
        .expect("seq")
    }

    /// Поставить строку `screen` с произвольным payload (для старых или
    /// испорченных записей).
    async fn raw_screen(&self, payload: serde_json::Value) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO outbox (chat_id, kind, payload, next_attempt_at, created_at)
             VALUES ($1, 'screen', $2, $3, $3)
             RETURNING seq",
        )
        .bind(self.chat)
        .bind(payload)
        .bind(self.now)
        .fetch_one(&self.pool)
        .await
        .expect("raw screen")
    }

    /// Поставить строку `message` с произвольным payload (для испорченных
    /// записей).
    async fn raw_message(&self, payload: serde_json::Value) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO outbox (chat_id, kind, payload, next_attempt_at, created_at)
             VALUES ($1, 'message', $2, $3, $3)
             RETURNING seq",
        )
        .bind(self.chat)
        .bind(payload)
        .bind(self.now)
        .fetch_one(&self.pool)
        .await
        .expect("raw message")
    }

    /// Поставить носитель reply-клавиатуры.
    async fn keyboard(&self, html: &str) -> i64 {
        let mut conn = self.pool.acquire().await.expect("conn");
        outbox::enqueue(
            &mut conn,
            self.chat,
            &Outgoing::Keyboard {
                html: html.into(),
                rows: vec![vec!["🏠 Меню".into()]],
            },
            None,
            self.now,
        )
        .await
        .expect("enqueue")
        .expect("seq")
    }

    /// Поставить строку `keyboard` с произвольным payload (для испорченных
    /// записей).
    async fn raw_keyboard(&self, payload: serde_json::Value) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO outbox (chat_id, kind, payload, next_attempt_at, created_at)
             VALUES ($1, 'keyboard', $2, $3, $3)
             RETURNING seq",
        )
        .bind(self.chat)
        .bind(payload)
        .bind(self.now)
        .fetch_one(&self.pool)
        .await
        .expect("raw keyboard")
    }

    /// `keyboard_message_id` чата (носитель клавиатуры).
    async fn keyboard_message_id(&self) -> Option<i64> {
        sqlx::query_scalar("SELECT keyboard_message_id FROM telegram_views WHERE chat_id = $1")
            .bind(self.chat)
            .fetch_optional(&self.pool)
            .await
            .expect("view")
            .flatten()
    }

    /// `placement` последней ожидающей строки экрана.
    async fn pending_placement(&self) -> String {
        sqlx::query_scalar(
            "SELECT payload->>'placement' FROM outbox
             WHERE chat_id = $1 AND status = 'pending' AND kind = 'screen'
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(self.chat)
        .fetch_one(&self.pool)
        .await
        .expect("pending placement")
    }

    async fn edit(&self, message_id: i64, html: &str) -> i64 {
        let mut conn = self.pool.acquire().await.expect("conn");
        outbox::enqueue(
            &mut conn,
            self.chat,
            &Outgoing::Edit {
                message_id,
                html: html.into(),
                resend_if_gone: true,
            },
            None,
            self.now,
        )
        .await
        .expect("enqueue")
        .expect("seq")
    }

    /// Правка без повторной отправки (0018, решение 3): `resend_if_gone = false`.
    async fn edit_no_resend(&self, message_id: i64, html: &str) -> i64 {
        let mut conn = self.pool.acquire().await.expect("conn");
        outbox::enqueue(
            &mut conn,
            self.chat,
            &Outgoing::Edit {
                message_id,
                html: html.into(),
                resend_if_gone: false,
            },
            None,
            self.now,
        )
        .await
        .expect("enqueue")
        .expect("seq")
    }

    /// Поставить строку `edit` с произвольным payload (для старых строк без
    /// `resend_if_gone`).
    async fn raw_edit(&self, payload: serde_json::Value) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO outbox (chat_id, kind, payload, next_attempt_at, created_at)
             VALUES ($1, 'edit', $2, $3, $3)
             RETURNING seq",
        )
        .bind(self.chat)
        .bind(payload)
        .bind(self.now)
        .fetch_one(&self.pool)
        .await
        .expect("raw edit")
    }

    async fn message(&self, html: &str, key: Option<&str>) -> Option<i64> {
        let mut conn = self.pool.acquire().await.expect("conn");
        outbox::enqueue(
            &mut conn,
            self.chat,
            &Outgoing::Message {
                html: html.into(),
                rich: true,
                delete_after: None,
                disable_preview: false,
                replaces: Vec::new(),
            },
            key,
            self.now,
        )
        .await
        .expect("enqueue")
    }

    async fn message_expiring(
        &self,
        html: &str,
        delete_after: u32,
        key: Option<&str>,
    ) -> Option<i64> {
        let mut conn = self.pool.acquire().await.expect("conn");
        outbox::enqueue(
            &mut conn,
            self.chat,
            &Outgoing::Message {
                html: html.into(),
                rich: true,
                delete_after: Some(delete_after),
                disable_preview: false,
                replaces: Vec::new(),
            },
            key,
            self.now,
        )
        .await
        .expect("enqueue")
    }

    /// Сообщение, заменяющее прежние (0017, решение 5): после доставки
    /// ставит cleanup-удаления id из `replaces`.
    async fn message_replacing(
        &self,
        html: &str,
        replaces: Vec<i64>,
        key: Option<&str>,
    ) -> Option<i64> {
        let mut conn = self.pool.acquire().await.expect("conn");
        outbox::enqueue(
            &mut conn,
            self.chat,
            &Outgoing::Message {
                html: html.into(),
                rich: true,
                delete_after: None,
                disable_preview: false,
                replaces,
            },
            key,
            self.now,
        )
        .await
        .expect("enqueue")
    }

    async fn delete(&self, message_id: i64) -> i64 {
        self.delete_keyed(message_id, None).await
    }

    async fn delete_keyed(&self, message_id: i64, key: Option<&str>) -> i64 {
        let mut conn = self.pool.acquire().await.expect("conn");
        outbox::enqueue(
            &mut conn,
            self.chat,
            &Outgoing::Delete {
                message_id,
                cleanup: false,
            },
            key,
            self.now,
        )
        .await
        .expect("enqueue")
        .expect("seq")
    }

    /// Уборка сообщения бота (0017): отказ удаления не засыпает вид чата.
    async fn delete_cleanup(&self, message_id: i64) -> i64 {
        let mut conn = self.pool.acquire().await.expect("conn");
        outbox::enqueue(
            &mut conn,
            self.chat,
            &Outgoing::Delete {
                message_id,
                cleanup: true,
            },
            None,
            self.now,
        )
        .await
        .expect("enqueue")
        .expect("seq")
    }

    /// Отложенное удаление уборки сообщения (0017, решение 4): ключ
    /// `notice_expire_key`, время выполнения `run_at`.
    async fn notice_delete_at(&self, chat: i64, message_id: i64, run_at: DateTime<Utc>) -> i64 {
        let mut conn = self.pool.acquire().await.expect("conn");
        let key = outbox::notice_expire_key(chat, message_id, self.now);
        outbox::enqueue_at(
            &mut conn,
            chat,
            &Outgoing::Delete {
                message_id,
                cleanup: true,
            },
            Some(&key),
            self.now,
            run_at,
        )
        .await
        .expect("enqueue")
        .expect("seq")
    }

    /// Создать строку вида чата, чтобы проверить `buried`.
    async fn put_view(&self) {
        let mut conn = self.pool.acquire().await.expect("conn");
        views::set(
            &mut conn,
            self.chat,
            "menu",
            &serde_json::json!({}),
            self.now,
        )
        .await
        .expect("view");
    }

    async fn set_buried(&self, buried: bool) {
        sqlx::query("UPDATE telegram_views SET buried = $2 WHERE chat_id = $1")
            .bind(self.chat)
            .bind(buried)
            .execute(&self.pool)
            .await
            .expect("buried");
    }

    async fn buried(&self) -> bool {
        let mut conn = self.pool.acquire().await.expect("conn");
        views::get(&mut conn, self.chat)
            .await
            .expect("view")
            .expect("view exists")
            .buried
    }

    async fn view_message(&self) -> Option<i64> {
        let mut conn = self.pool.acquire().await.expect("conn");
        views::get(&mut conn, self.chat)
            .await
            .expect("view")
            .expect("view exists")
            .message_id
    }

    async fn pass(&mut self) -> usize {
        self.worker
            .run_once(self.now, self.clock)
            .await
            .expect("pass")
    }

    /// Пройти вперёд на `by` и сделать проход.
    async fn pass_after(&mut self, by: StdDuration) -> usize {
        self.clock += by;
        self.now += Duration::from_std(by).expect("duration");
        self.pass().await
    }

    async fn row(&self, seq: i64) -> (String, i32, Option<String>, Option<i64>) {
        sqlx::query_as(
            "SELECT status::text, attempts, last_error, message_id FROM outbox WHERE seq = $1",
        )
        .bind(seq)
        .fetch_one(&self.pool)
        .await
        .expect("row")
    }

    async fn payload_text(&self, seq: i64) -> String {
        sqlx::query_scalar("SELECT payload::text FROM outbox WHERE seq = $1")
            .bind(seq)
            .fetch_one(&self.pool)
            .await
            .expect("payload")
    }

    /// Строки удаления чата: `(seq, payload, next_attempt_at, dedupe_key)`.
    async fn delete_rows(&self) -> Vec<(i64, String, DateTime<Utc>, Option<String>)> {
        sqlx::query_as(
            "SELECT seq, payload::text, next_attempt_at, dedupe_key FROM outbox
             WHERE chat_id = $1 AND kind = 'delete'
             ORDER BY seq",
        )
        .bind(self.chat)
        .fetch_all(&self.pool)
        .await
        .expect("delete rows")
    }

    /// Подвинуть время стенда без прохода воркера.
    fn advance(&mut self, by: StdDuration) {
        self.clock += by;
        self.now += Duration::from_std(by).expect("duration");
    }
}

const SECOND: StdDuration = StdDuration::from_secs(1);

/// Сериализует тесты, которые могут увеличить `outbox_dead_total`: реестр
/// метрик общий на процесс, и параллельный dead-letter соседнего теста сломал
/// бы проверку «метрика не выросла».
static DEAD_METRIC: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn counter(text: &str, series: &str) -> f64 {
    text.lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            if parts.next()? != series {
                return None;
            }
            parts.next()?.parse().ok()
        })
        .unwrap_or(0.0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screen_is_sent_once_then_edited_in_place() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);

    rig.screen("<p>первый</p>").await;
    assert_eq!(rig.pass().await, 1);
    rig.screen("<p>второй</p>").await;
    assert_eq!(rig.pass_after(SECOND).await, 1);

    let calls = rig.fake.calls();
    let Call::SendRich { id: sent_id, .. } = &calls[0] else {
        panic!("send expected: {calls:?}")
    };
    assert!(
        matches!(&calls[1], Call::EditRich { id, .. } if id == sent_id),
        "{calls:?}"
    );
    assert_eq!(rig.fake.messages(rig.chat).len(), 1);
    let mut conn = db.pool.acquire().await.expect("conn");
    let view = views::get(&mut conn, rig.chat)
        .await
        .expect("view")
        .expect("some");
    assert_eq!(view.message_id, Some(rig.fake.messages(rig.chat)[0].0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undeliverable_edit_deletes_old_message_and_sends_exactly_one_new() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.screen("<p>первый</p>").await;
    rig.pass().await;
    let (old_id, _) = rig.fake.messages(rig.chat)[0].clone();
    rig.fake.reject_edits(Some(TelegramError::MessageGone));
    rig.fake.clear_calls();

    rig.screen("<p>второй</p>").await;
    assert_eq!(rig.pass_after(SECOND).await, 1);

    let calls = rig.fake.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(matches!(&calls[0], Call::Delete { id, .. } if *id == old_id));
    let Call::SendRich { id: new_id, .. } = &calls[1] else {
        panic!("send expected: {calls:?}")
    };
    assert_ne!(*new_id, old_id);
    assert_eq!(rig.fake.messages(rig.chat).len(), 1);
    let mut conn = db.pool.acquire().await.expect("conn");
    let view = views::get(&mut conn, rig.chat)
        .await
        .expect("view")
        .expect("some");
    assert_eq!(view.message_id, Some(*new_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivered_message_buries_the_view() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.put_view().await;
    assert!(!rig.buried().await);

    rig.message("<p>напоминание</p>", None)
        .await
        .expect("message");
    assert_eq!(rig.pass().await, 1);

    assert!(
        rig.buried().await,
        "a delivered message must bury the active view"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editing_a_notification_keeps_the_buried_flag() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.put_view().await;
    rig.message("<p>уведомление</p>", None)
        .await
        .expect("message");
    rig.pass().await;

    for (buried, html) in [(false, "<p>правка 1</p>"), (true, "<p>правка 2</p>")] {
        rig.set_buried(buried).await;
        let message_id = rig.fake.messages(rig.chat).last().expect("notification").0;
        let seq = rig.edit(message_id, html).await;
        assert_eq!(rig.pass_after(SECOND).await, 1);
        assert_eq!(rig.row(seq).await.0, "sent");
        assert_eq!(
            rig.buried().await,
            buried,
            "an edit must keep the buried flag"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_fallback_with_a_new_message_buries_the_view() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.put_view().await;
    rig.message("<p>уведомление</p>", None)
        .await
        .expect("message");
    rig.pass().await;
    rig.set_buried(false).await;
    rig.fake.reject_edits(Some(TelegramError::MessageGone));
    let message_id = rig.fake.messages(rig.chat).last().expect("notification").0;

    let seq = rig.edit(message_id, "<p>запасной</p>").await;
    assert_eq!(rig.pass_after(SECOND).await, 1);

    assert_eq!(rig.row(seq).await.0, "sent");
    assert!(
        rig.buried().await,
        "a new message sent instead of the edit lands below the anchor"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_without_resend_of_a_gone_message_sends_nothing() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.put_view().await;
    rig.message("<p>уведомление</p>", None)
        .await
        .expect("message");
    rig.pass().await;
    rig.set_buried(false).await;
    rig.fake.reject_edits(Some(TelegramError::MessageGone));
    rig.fake.clear_calls();
    let message_id = rig.fake.messages(rig.chat).last().expect("notification").0;

    let seq = rig.edit_no_resend(message_id, "<p>правка</p>").await;
    assert_eq!(rig.pass_after(SECOND).await, 1);

    let (status, _, _, row_message_id) = rig.row(seq).await;
    assert_eq!(status, "sent");
    assert_eq!(
        row_message_id,
        Some(message_id),
        "the original message id is kept"
    );
    assert!(
        rig.fake.calls().is_empty(),
        "nothing must be sent or deleted: {:?}",
        rig.fake.calls()
    );
    assert_eq!(rig.fake.messages(rig.chat).len(), 1);
    assert!(
        !rig.buried().await,
        "a gone message must not bury the view when resend is off"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_edit_row_without_resend_if_gone_still_resends_when_gone() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.put_view().await;
    rig.message("<p>уведомление</p>", None)
        .await
        .expect("message");
    rig.pass().await;
    rig.set_buried(false).await;
    rig.fake.reject_edits(Some(TelegramError::MessageGone));
    let message_id = rig.fake.messages(rig.chat).last().expect("notification").0;

    let seq = rig
        .raw_edit(serde_json::json!({"html": "<p>запасной</p>", "message_id": message_id}))
        .await;
    assert_eq!(rig.pass_after(SECOND).await, 1);

    assert_eq!(rig.row(seq).await.0, "sent");
    let calls = rig.fake.calls();
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::SendRich { id, .. } if *id != message_id)),
        "an old row without the field must resend as a new message: {calls:?}"
    );
    assert_eq!(rig.fake.messages(rig.chat).len(), 1);
    assert!(
        rig.buried().await,
        "an old row keeps the old behaviour: the new message buries the view"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screen_placement_picks_edit_or_new_message() {
    for placement in [Placement::InPlace, Placement::Visible, Placement::Fresh] {
        for buried in [false, true] {
            let db = db().await;
            let mut rig = Rig::new(&db.pool);
            rig.screen("<p>первый</p>").await;
            assert_eq!(rig.pass().await, 1);
            let old_id = rig.view_message().await.expect("active message");
            rig.set_buried(buried).await;
            rig.fake.clear_calls();

            rig.screen_with("<p>второй</p>", placement).await;
            assert_eq!(
                rig.pass_after(SECOND).await,
                1,
                "{placement:?} with buried={buried}"
            );

            let calls = rig.fake.calls();
            let replaces = matches!(placement, Placement::Fresh)
                || (placement == Placement::Visible && buried);
            if replaces {
                assert!(
                    calls
                        .iter()
                        .any(|call| matches!(call, Call::SendRich { id, .. } if *id != old_id)),
                    "{placement:?} with buried={buried}: new message expected: {calls:?}"
                );
                assert!(
                    calls
                        .iter()
                        .any(|call| matches!(call, Call::Delete { id, .. } if *id == old_id)),
                    "{placement:?} with buried={buried}: old anchor delete expected: {calls:?}"
                );
                assert!(
                    !rig.buried().await,
                    "{placement:?} with buried={buried}: a new screen is visible"
                );
            } else {
                assert_eq!(
                    calls,
                    vec![Call::EditRich {
                        chat: rig.chat,
                        id: old_id,
                        html: "<p>второй</p>".into(),
                    }],
                    "{placement:?} with buried={buried}: in-place edit expected"
                );
                assert_eq!(
                    rig.buried().await,
                    buried,
                    "{placement:?} with buried={buried}: an edit keeps buried"
                );
            }
            assert_eq!(
                rig.fake.messages(rig.chat).len(),
                1,
                "{placement:?} with buried={buried}: exactly one live screen"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screen_without_active_message_is_always_sent_new() {
    for placement in [Placement::InPlace, Placement::Visible, Placement::Fresh] {
        let db = db().await;
        let mut rig = Rig::new(&db.pool);
        let seq = rig.screen_with("<p>экран</p>", placement).await;

        assert_eq!(rig.pass().await, 1, "{placement:?}");
        assert_eq!(rig.row(seq).await.0, "sent", "{placement:?}");
        assert!(
            matches!(rig.fake.calls().first(), Some(Call::SendRich { .. })),
            "{placement:?}: a new message expected"
        );
        assert!(
            !rig.buried().await,
            "{placement:?}: a new screen is visible"
        );
        assert!(rig.view_message().await.is_some(), "{placement:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_anchor_delete_does_not_block_a_fresh_screen() {
    for error in [
        TelegramError::MessageUndeletable,
        TelegramError::Transient("503".into()),
    ] {
        let db = db().await;
        let mut rig = Rig::new(&db.pool);
        rig.screen("<p>первый</p>").await;
        assert_eq!(rig.pass().await, 1);
        let old_id = rig.view_message().await.expect("active message");
        rig.fake.reject_deletes(Some(error));
        rig.fake.clear_calls();

        let seq = rig.screen_with("<p>второй</p>", Placement::Fresh).await;
        assert_eq!(rig.pass_after(SECOND).await, 1);

        assert_eq!(rig.row(seq).await.0, "sent");
        let new_id = rig.view_message().await.expect("new message");
        assert_ne!(new_id, old_id);
        assert!(
            rig.fake
                .calls()
                .iter()
                .any(|call| matches!(call, Call::SendRich { id, .. } if *id == new_id)),
            "the new screen must be sent even when the old anchor cannot be deleted"
        );
        assert!(!rig.buried().await);
        assert_eq!(
            rig.fake.messages(rig.chat).len(),
            2,
            "the old anchor stays when Telegram refuses to delete it"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_gone_on_in_place_edit_replaces_the_screen() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.screen("<p>первый</p>").await;
    assert_eq!(rig.pass().await, 1);
    let old_id = rig.view_message().await.expect("active message");
    rig.fake.reject_edits(Some(TelegramError::MessageGone));
    rig.fake.clear_calls();

    let seq = rig.screen_with("<p>второй</p>", Placement::InPlace).await;
    assert_eq!(rig.pass_after(SECOND).await, 1);

    assert_eq!(rig.row(seq).await.0, "sent");
    let calls = rig.fake.calls();
    assert!(
        matches!(&calls[0], Call::Delete { id, .. } if *id == old_id),
        "{calls:?}"
    );
    let Call::SendRich { id: new_id, .. } = &calls[1] else {
        panic!("send expected: {calls:?}")
    };
    assert_ne!(*new_id, old_id);
    assert_eq!(rig.view_message().await, Some(*new_id));
    assert_eq!(rig.fake.messages(rig.chat).len(), 1);
    assert!(!rig.buried().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn evicting_screen_keeps_the_strongest_placement() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.screen("<p>первый</p>").await;
    assert_eq!(rig.pass().await, 1);
    let old_id = rig.view_message().await.expect("active message");
    rig.fake.clear_calls();

    let fresh = rig.screen_with("<p>старт</p>", Placement::Fresh).await;
    rig.screen_with("<p>кнопка</p>", Placement::InPlace).await;
    assert_eq!(rig.row(fresh).await.0, "skipped");

    assert_eq!(rig.pass_after(SECOND).await, 1);

    let calls = rig.fake.calls();
    assert!(
        calls.iter().any(|call| matches!(
            call,
            Call::SendRich { id, html, .. } if *id != old_id && html == "<p>кнопка</p>"
        )),
        "the evicting in_place screen must inherit fresh and be sent new: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == old_id)),
        "the old anchor must be deleted: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::EditRich { .. })),
        "an evicted fresh screen must not turn into an edit: {calls:?}"
    );
    assert_eq!(rig.fake.messages(rig.chat).len(), 1);
    assert_eq!(rig.fake.messages(rig.chat)[0].1, "<p>кнопка</p>");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn evicting_screen_takes_the_strongest_placement_in_any_order() {
    for (first, second, expected) in [
        (Placement::InPlace, Placement::Visible, "visible"),
        (Placement::Visible, Placement::InPlace, "visible"),
        (Placement::Visible, Placement::Fresh, "fresh"),
        (Placement::Fresh, Placement::Visible, "fresh"),
        (Placement::InPlace, Placement::Fresh, "fresh"),
        (Placement::Fresh, Placement::InPlace, "fresh"),
    ] {
        let db = db().await;
        let rig = Rig::new(&db.pool);
        rig.screen_with("<p>первый</p>", first).await;
        rig.screen_with("<p>второй</p>", second).await;

        assert_eq!(
            rig.pending_placement().await,
            expected,
            "{first:?} then {second:?} must end as {expected}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screen_with_unknown_placement_is_dead_as_invalid_payload() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig
        .raw_screen(serde_json::json!({"html": "<p>экран</p>", "placement": "sometimes"}))
        .await;

    assert_eq!(rig.pass().await, 0);
    assert_eq!(
        rig.row(seq).await,
        ("dead".into(), 0, Some("invalid_payload".into()), None)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_with_invalid_delete_after_is_dead_as_invalid_payload() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig
        .raw_message(serde_json::json!({
            "html": "<p>секрет</p>",
            "rich": true,
            "delete_after": -1
        }))
        .await;

    assert_eq!(rig.pass().await, 0);
    assert_eq!(
        rig.row(seq).await,
        ("dead".into(), 0, Some("invalid_payload".into()), None)
    );
    assert!(
        rig.fake.sent().is_empty(),
        "an invalid delete_after must not send the message: {:?}",
        rig.fake.calls()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchanged_content_is_not_an_error() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.screen("<p>то же</p>").await;
    rig.pass().await;

    let seq = rig.screen("<p>то же</p>").await;
    assert_eq!(rig.pass_after(SECOND).await, 1);

    assert_eq!(rig.row(seq).await.0, "sent");
    assert_eq!(rig.fake.messages(rig.chat).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn too_many_requests_defers_by_retry_after_without_losing_the_message() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig.message("<p>важное</p>", None).await.expect("seq");
    rig.fake.fail_next(TelegramError::RetryAfter(5));

    assert_eq!(rig.pass().await, 0);
    let (status, attempts, error, _) = rig.row(seq).await;
    assert_eq!(
        (status.as_str(), attempts, error.as_deref()),
        ("pending", 0, Some("retry_after"))
    );

    // Раньше срока сообщение не уходит.
    assert_eq!(rig.pass_after(StdDuration::from_secs(4)).await, 0);
    assert!(rig.fake.sent().is_empty());

    // После срока уходит ровно один раз.
    assert_eq!(rig.pass_after(StdDuration::from_secs(2)).await, 1);
    assert_eq!(rig.fake.sent().len(), 1);
    assert_eq!(rig.row(seq).await.0, "sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn temporary_failure_backs_off_keeps_order_and_then_dies() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let head = rig.message("<p>первое</p>", None).await.expect("seq");
    let tail = rig.message("<p>второе</p>", None).await.expect("seq");

    // Пока первое сообщение ждёт повтора, второе его не обгоняет.
    rig.fake.fail_next(TelegramError::Transient("503".into()));
    assert_eq!(rig.pass().await, 0);
    assert_eq!(rig.row(head).await.1, 1);
    assert_eq!(rig.pass_after(SECOND / 2).await, 0);
    assert_eq!(rig.row(tail).await.0, "pending");
    assert!(rig.fake.sent().is_empty());

    // Затем порядок сохраняется: сначала первое, потом второе.
    assert_eq!(rig.pass_after(SECOND * 2).await, 1);
    assert_eq!(rig.pass_after(SECOND * 2).await, 1);
    let order: Vec<String> = rig
        .fake
        .sent()
        .into_iter()
        .map(|call| match call {
            Call::SendRich { html, .. } | Call::Send { html, .. } => html,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(order, ["<p>первое</p>", "<p>второе</p>"]);

    // Постоянная недоступность: после MAX_ATTEMPTS сообщение в dead-letter.
    let doomed = rig.message("<p>обречено</p>", None).await.expect("seq");
    for _ in 0..MAX_ATTEMPTS {
        rig.fake
            .fail_next(TelegramError::Transient("timeout".into()));
        rig.pass_after(StdDuration::from_secs(400)).await;
    }
    assert_eq!(rig.row(doomed).await.0, "dead");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_bot_is_dead_immediately_and_does_not_block_the_chat() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let first = rig.message("<p>a</p>", None).await.expect("seq");
    let second = rig.message("<p>b</p>", None).await.expect("seq");
    rig.fake
        .fail_next(TelegramError::Forbidden("blocked".into()));

    rig.pass().await;
    assert_eq!(
        rig.row(first).await,
        ("dead".into(), 0, Some("forbidden".into()), None)
    );

    rig.pass_after(SECOND).await;
    assert_eq!(rig.row(second).await.0, "sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_chat_rate_limit_is_one_message_per_second() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    for n in 0..3 {
        rig.message(&format!("<p>{n}</p>"), None).await;
    }

    assert_eq!(rig.pass().await, 1);
    assert_eq!(rig.pass_after(StdDuration::from_millis(400)).await, 0);
    assert_eq!(rig.pass_after(StdDuration::from_millis(400)).await, 0);
    assert_eq!(rig.pass_after(StdDuration::from_millis(300)).await, 1);
    assert_eq!(rig.pass_after(SECOND).await, 1);
    assert_eq!(rig.fake.sent().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_screens_are_collapsed_to_the_latest() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let first = rig.screen("<p>1</p>").await;
    rig.screen("<p>2</p>").await;
    rig.screen("<p>3</p>").await;

    assert_eq!(rig.pass().await, 1);

    let messages = rig.fake.messages(rig.chat);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].1, "<p>3</p>");
    assert_eq!(rig.row(first).await.0, "skipped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dedupe_key_prevents_duplicates_and_sent_payload_is_redacted() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let key = format!("test:{}", rig.chat);

    let first = rig
        .message("<p>https://t.me/bot?start=SECRETCODE</p>", Some(&key))
        .await;
    let second = rig.message("<p>другое</p>", Some(&key)).await;
    assert!(first.is_some());
    assert!(second.is_none());

    rig.pass().await;

    let payload: String = sqlx::query_scalar("SELECT payload::text FROM outbox WHERE seq = $1")
        .bind(first.expect("seq"))
        .fetch_one(&db.pool)
        .await
        .expect("payload");
    assert!(
        !payload.contains("SECRETCODE"),
        "delivered content must not stay in the outbox: {payload}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_message_waits_without_blocking_later_ones() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let later = rig.message("<p>позже</p>", None).await.expect("seq");
    sqlx::query("UPDATE outbox SET next_attempt_at = $2 WHERE seq = $1")
        .bind(later)
        .bind(rig.now + Duration::hours(1))
        .execute(&db.pool)
        .await
        .expect("schedule");
    let now_message = rig.message("<p>сейчас</p>", None).await.expect("seq");

    assert_eq!(rig.pass().await, 1);
    assert_eq!(rig.row(now_message).await.0, "sent");
    assert_eq!(rig.row(later).await.0, "pending");

    assert_eq!(rig.pass_after(StdDuration::from_secs(3_601)).await, 1);
    assert_eq!(rig.row(later).await.0, "sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skipped_and_dead_messages_do_not_keep_their_text() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);

    // Экран, замещённый новым, пропускается.
    let replaced = rig.screen("<p>SKIPPEDSECRET</p>").await;
    rig.screen("<p>актуальный</p>").await;
    assert_eq!(rig.row(replaced).await.0, "skipped");

    // Сообщение, отклонённое Telegram, становится мёртвым.
    let doomed = rig
        .message("<p>https://t.me/bot?start=DEADSECRET</p>", None)
        .await
        .expect("seq");
    rig.pass().await;
    rig.fake
        .fail_next(TelegramError::Forbidden("blocked".into()));
    rig.pass_after(SECOND).await;
    assert_eq!(rig.row(doomed).await.0, "dead");

    for (seq, secret) in [(replaced, "SKIPPEDSECRET"), (doomed, "DEADSECRET")] {
        let payload: String = sqlx::query_scalar("SELECT payload::text FROM outbox WHERE seq = $1")
            .bind(seq)
            .fetch_one(&db.pool)
            .await
            .expect("payload");
        assert!(
            !payload.contains(secret),
            "{secret} must be wiped from the outbox: {payload}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_delete_is_sent_and_removes_the_message() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig.delete(55).await;

    assert_eq!(rig.pass().await, 1);

    assert_eq!(rig.row(seq).await.0, "sent");
    assert_eq!(
        rig.fake.calls(),
        vec![Call::Delete {
            chat: rig.chat,
            id: 55
        }]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_not_found_counts_as_sent() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.fake.reject_deletes(Some(TelegramError::MessageGone));
    let seq = rig.delete(56).await;

    assert_eq!(rig.pass().await, 1);
    assert_eq!(rig.row(seq).await.0, "sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undeletable_message_is_skipped_and_buries_the_view_without_dead_metric() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.put_view().await;
    rig.fake
        .reject_deletes(Some(TelegramError::MessageUndeletable));
    let before = counter(&tasklerq::metrics::render(), "outbox_dead_total");
    let seq = rig.delete(57).await;

    assert_eq!(rig.pass().await, 0);

    assert_eq!(
        rig.row(seq).await,
        (
            "skipped".into(),
            0,
            Some("message_undeletable".into()),
            None
        )
    );
    let buried: bool = sqlx::query_scalar("SELECT buried FROM telegram_views WHERE chat_id = $1")
        .bind(rig.chat)
        .fetch_one(&db.pool)
        .await
        .expect("buried");
    assert!(buried, "an undeletable user message must bury the view");
    let after = counter(&tasklerq::metrics::render(), "outbox_dead_total");
    assert_eq!(
        after, before,
        "an undeletable message is skipped, not a dead-letter"
    );
    let payload: String = sqlx::query_scalar("SELECT payload::text FROM outbox WHERE seq = $1")
        .bind(seq)
        .fetch_one(&db.pool)
        .await
        .expect("payload");
    assert_eq!(
        payload, r#"{"redacted": true}"#,
        "the skipped delete payload must be redacted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn temporary_delete_failure_backs_off_and_keeps_the_row_pending() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.fake
        .reject_deletes(Some(TelegramError::Transient("503".into())));
    let seq = rig.delete(58).await;

    assert_eq!(rig.pass().await, 0);
    let (status, attempts, error, _) = rig.row(seq).await;
    assert_eq!(
        (status.as_str(), attempts, error.as_deref()),
        ("pending", 1, Some("transient"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permanently_failed_delete_is_dead_and_buries_the_view() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.put_view().await;
    rig.fake
        .reject_deletes(Some(TelegramError::BadRequest("bad".into())));
    let seq = rig.delete(61).await;

    assert_eq!(rig.pass().await, 0);

    assert_eq!(
        rig.row(seq).await,
        ("dead".into(), 0, Some("bad_request".into()), None)
    );
    assert!(
        rig.buried().await,
        "a dead delete leaves the user message in the chat, so the view is buried"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_exhausted_by_retries_is_dead_and_buries_the_view() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.put_view().await;
    rig.fake
        .reject_deletes(Some(TelegramError::Transient("503".into())));
    let seq = rig.delete(62).await;

    for _ in 0..MAX_ATTEMPTS {
        rig.pass_after(StdDuration::from_secs(400)).await;
    }

    assert_eq!(rig.row(seq).await.0, "dead");
    assert!(
        rig.buried().await,
        "a delete that exhausted its retries leaves the user message in the chat"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undeletable_cleanup_delete_is_skipped_without_burying_the_view() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.put_view().await;
    rig.fake
        .reject_deletes(Some(TelegramError::MessageUndeletable));
    let before = counter(&tasklerq::metrics::render(), "outbox_dead_total");
    let seq = rig.delete_cleanup(63).await;

    assert_eq!(rig.pass().await, 0);

    assert_eq!(
        rig.row(seq).await,
        (
            "skipped".into(),
            0,
            Some("message_undeletable".into()),
            None
        )
    );
    assert!(
        !rig.buried().await,
        "a cleanup delete removes a bot message, not a user message below the anchor"
    );
    let after = counter(&tasklerq::metrics::render(), "outbox_dead_total");
    assert_eq!(
        after, before,
        "an undeletable cleanup delete is skipped, not a dead-letter"
    );
    assert_eq!(
        rig.payload_text(seq).await,
        r#"{"redacted": true}"#,
        "the skipped delete payload must be redacted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permanently_failed_cleanup_delete_is_dead_without_burying_the_view() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.put_view().await;
    rig.fake
        .reject_deletes(Some(TelegramError::BadRequest("bad".into())));
    let seq = rig.delete_cleanup(64).await;

    assert_eq!(rig.pass().await, 0);

    assert_eq!(
        rig.row(seq).await,
        ("dead".into(), 0, Some("bad_request".into()), None)
    );
    assert!(
        !rig.buried().await,
        "a dead cleanup delete must not bury the view"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_delete_exhausted_by_retries_is_dead_without_burying_the_view() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.put_view().await;
    rig.fake
        .reject_deletes(Some(TelegramError::Transient("503".into())));
    let seq = rig.delete_cleanup(65).await;

    for _ in 0..MAX_ATTEMPTS {
        rig.pass_after(StdDuration::from_secs(400)).await;
    }

    assert_eq!(rig.row(seq).await.0, "dead");
    assert!(
        !rig.buried().await,
        "a cleanup delete that exhausted its retries must not bury the view"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_delete_row_without_cleanup_is_delivered_as_regular_delete() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    // Старая строка, вставленная SQL-ом без поля `cleanup`.
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload, next_attempt_at, created_at)
         VALUES ($1, 'delete', $2, $3, $3)
         RETURNING seq",
    )
    .bind(rig.chat)
    .bind(serde_json::json!({"message_id": 66}))
    .bind(rig.now)
    .fetch_one(&db.pool)
    .await
    .expect("legacy delete");

    assert_eq!(rig.pass().await, 1);

    assert_eq!(rig.row(seq).await.0, "sent");
    assert_eq!(
        rig.fake.calls(),
        vec![Call::Delete {
            chat: rig.chat,
            id: 66
        }]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_rate_limit_defers_without_spending_an_attempt() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.fake.reject_deletes(Some(TelegramError::RetryAfter(5)));
    let seq = rig.delete(59).await;

    assert_eq!(rig.pass().await, 0);
    let (status, attempts, error, _) = rig.row(seq).await;
    assert_eq!(
        (status.as_str(), attempts, error.as_deref()),
        ("pending", 0, Some("retry_after"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_then_screen_are_delivered_in_two_passes_at_the_same_clock() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let delete = rig.delete(60).await;
    let screen = rig.screen("<p>экран</p>").await;

    // Кандидаты отбираются один раз: экран за ожидающим удалением попадёт
    // только во второй проход. Часы при этом не двигаются — удаление не
    // должно занимать поминутную квоту чата.
    assert_eq!(rig.pass().await, 1);
    assert_eq!(rig.row(delete).await.0, "sent");
    assert_eq!(rig.row(screen).await.0, "pending");

    assert_eq!(rig.pass().await, 1);
    assert_eq!(rig.row(screen).await.0, "sent");

    let calls = rig.fake.calls();
    assert!(matches!(&calls[0], Call::Delete { id, .. } if *id == 60));
    assert!(
        matches!(&calls[1], Call::SendRich { html, .. } if html == "<p>экран</p>"),
        "{calls:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivered_message_schedules_delete_from_the_delivery_time() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig
        .message_expiring("<p>секрет</p>", 3_600, None)
        .await
        .expect("seq");

    // Доставили через 10 минут после постановки: отсчёт идёт от доставки.
    assert_eq!(rig.pass_after(StdDuration::from_secs(600)).await, 1);
    let delivered_at = rig.now;

    let (status, _, _, message_id) = rig.row(seq).await;
    let message_id = message_id.expect("message id");
    assert_eq!(status, "sent");
    assert_eq!(
        rig.payload_text(seq).await,
        r#"{"redacted": true}"#,
        "the delivered message payload must be wiped"
    );

    let deletes = rig.delete_rows().await;
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    let (delete_seq, payload, next_attempt_at, key) = &deletes[0];
    assert_eq!(
        *payload,
        format!(r#"{{"message_id": {message_id}}}"#),
        "the delete row must carry only the message id"
    );
    assert_eq!(
        (*next_attempt_at - (delivered_at + Duration::seconds(3_600)))
            .num_milliseconds()
            .abs(),
        0,
        "the delete must be scheduled from delivery, not from enqueue"
    );
    let expected_key = format!("expire:{}:{message_id}", rig.chat);
    assert_eq!(key.as_deref(), Some(expected_key.as_str()));
    assert_eq!(rig.row(*delete_seq).await.0, "pending");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_delete_does_not_hold_the_chat_and_fires_on_time() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.message_expiring("<p>секрет</p>", 3_600, None)
        .await
        .expect("seq");
    assert_eq!(rig.pass_after(StdDuration::from_secs(600)).await, 1);
    let message_id = rig.fake.messages(rig.chat)[0].0;
    let delete_seq = rig.delete_rows().await[0].0;

    // Следующее сообщение того же чата уходит сразу: отложенная строка
    // удаления очередь не держит.
    let next = rig.message("<p>следующее</p>", None).await.expect("seq");
    assert_eq!(rig.pass_after(SECOND).await, 1);
    assert_eq!(rig.row(next).await.0, "sent");
    assert_eq!(rig.row(delete_seq).await.0, "pending");

    // За секунду до срока удаления нет.
    assert_eq!(rig.pass_after(StdDuration::from_secs(3_598)).await, 0);
    assert!(
        !rig.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == message_id)),
        "the message must not be deleted before its hour is up"
    );

    // Ровно через час после доставки — удаление.
    assert_eq!(rig.pass_after(SECOND).await, 1);
    assert_eq!(rig.row(delete_seq).await.0, "sent");
    assert!(
        rig.fake.calls().iter().any(
            |call| matches!(call, Call::Delete { chat, id } if *chat == rig.chat && *id == message_id)
        ),
        "{:?}",
        rig.fake.calls()
    );
    assert!(
        rig.fake
            .messages(rig.chat)
            .iter()
            .all(|(id, _)| *id != message_id)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn button_delete_is_not_swallowed_by_expire_and_the_timer_is_message_gone() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.message_expiring("<p>секрет</p>", 3_600, None)
        .await
        .expect("seq");
    assert_eq!(rig.pass_after(StdDuration::from_secs(600)).await, 1);
    let message_id = rig.fake.messages(rig.chat)[0].0;
    let timer = rig.delete_rows().await[0].0;

    // Кнопка «Я сохранил» через минуту: свой ключ, своя строка.
    rig.advance(StdDuration::from_secs(60));
    let button = rig
        .delete_keyed(
            message_id,
            Some(&format!("delete:{}:{message_id}", rig.chat)),
        )
        .await;
    assert!(
        rig.delete_rows().await.len() == 2,
        "the button delete must not be collapsed into the expire row"
    );
    assert_eq!(rig.pass().await, 1);
    assert_eq!(rig.row(button).await.0, "sent");
    assert!(rig.fake.messages(rig.chat).is_empty());
    assert_eq!(rig.row(timer).await.0, "pending");

    // В срок таймер получает от Telegram «сообщения нет» — это успех.
    rig.fake.reject_deletes(Some(TelegramError::MessageGone));
    let before = counter(&tasklerq::metrics::render(), "outbox_dead_total");
    assert_eq!(rig.pass_after(StdDuration::from_secs(3_540)).await, 1);
    assert_eq!(
        rig.row(timer).await,
        ("sent".into(), 0, None, Some(message_id))
    );
    let after = counter(&tasklerq::metrics::render(), "outbox_dead_total");
    assert_eq!(
        after, before,
        "MessageGone on the timer delete is a success, not a dead-letter"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_rows_without_delete_after_never_schedule_deletion() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);

    // Старая строка, вставленная SQL-ом без поля.
    let legacy = sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload, next_attempt_at, created_at)
         VALUES ($1, 'message', $2, $3, $3)
         RETURNING seq",
    )
    .bind(rig.chat)
    .bind(serde_json::json!({"html": "<p>старое</p>", "rich": true}))
    .bind(rig.now)
    .fetch_one(&db.pool)
    .await
    .expect("legacy");
    let plain = rig.message("<p>обычное</p>", None).await.expect("seq");

    assert_eq!(rig.pass().await, 1);
    assert_eq!(rig.pass_after(SECOND).await, 1);

    assert_eq!(rig.row(legacy).await.0, "sent");
    assert_eq!(rig.row(plain).await.0, "sent");
    assert!(
        rig.delete_rows().await.is_empty(),
        "a message without delete_after must not schedule a delete"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_expire_row_is_not_duplicated() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    // Первая же отправка подделки получает id 1.
    let key = format!("expire:{}:1", rig.chat);
    let run_at = rig.now + Duration::hours(1);
    let mut conn = rig.pool.acquire().await.expect("conn");
    let existing = outbox::enqueue_at(
        &mut conn,
        rig.chat,
        &Outgoing::Delete {
            message_id: 1,
            cleanup: false,
        },
        Some(&key),
        rig.now,
        run_at,
    )
    .await
    .expect("enqueue")
    .expect("seq");
    drop(conn);

    let message = rig
        .message_expiring("<p>секрет</p>", 3_600, None)
        .await
        .expect("seq");
    assert_eq!(rig.pass().await, 1);
    assert_eq!(rig.row(message).await.3, Some(1));

    let rows: Vec<(i64, DateTime<Utc>)> = sqlx::query_as(
        "SELECT seq, next_attempt_at FROM outbox
         WHERE chat_id = $1 AND kind = 'delete'
         ORDER BY seq",
    )
    .bind(rig.chat)
    .fetch_all(&db.pool)
    .await
    .expect("rows");
    assert_eq!(
        rows.len(),
        1,
        "a conflicting expire key must not add a second row"
    );
    assert_eq!(rows[0].0, existing);
    assert_eq!(
        (rows[0].1 - run_at).num_milliseconds().abs(),
        0,
        "the pre-existing row keeps its schedule"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_delivery_does_not_schedule_deletion() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig
        .message_expiring("<p>секрет</p>", 3_600, None)
        .await
        .expect("seq");
    rig.fake
        .fail_next(TelegramError::Forbidden("blocked".into()));

    assert_eq!(rig.pass().await, 0);

    assert_eq!(rig.row(seq).await.0, "dead");
    assert!(
        rig.delete_rows().await.is_empty(),
        "an undelivered message has no id to delete"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivered_message_deletes_the_replaced_messages_after_delivery() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig
        .message_replacing("<p>новое напоминание</p>", vec![71, 72], None)
        .await
        .expect("seq");

    // До доставки нового сообщения удалений прежних нет.
    assert!(rig.delete_rows().await.is_empty());

    assert_eq!(rig.pass().await, 1);
    assert_eq!(rig.row(seq).await.0, "sent");

    let deletes = rig.delete_rows().await;
    assert_eq!(deletes.len(), 2, "{deletes:?}");
    for (id, (delete_seq, payload, _, key)) in [71, 72].into_iter().zip(deletes) {
        assert_eq!(key, Some(outbox::replace_key(rig.chat, id)));
        let payload: serde_json::Value = serde_json::from_str(&payload).expect("payload");
        assert_eq!(payload["message_id"], id);
        assert_eq!(payload["cleanup"], true);
        assert_eq!(rig.row(delete_seq).await.0, "pending");
    }

    // Следующие проходы доставляют оба удаления: за проход воркер берёт
    // только голову очереди чата.
    rig.fake.clear_calls();
    assert_eq!(rig.pass_after(SECOND).await, 1);
    assert_eq!(rig.pass_after(SECOND).await, 1);
    assert_eq!(
        rig.fake.calls(),
        vec![
            Call::Delete {
                chat: rig.chat,
                id: 71
            },
            Call::Delete {
                chat: rig.chat,
                id: 72
            },
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dead_replacement_does_not_delete_the_previous_message() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig
        .message_replacing("<p>новое</p>", vec![71], None)
        .await
        .expect("seq");
    rig.fake
        .fail_next(TelegramError::Forbidden("blocked".into()));

    assert_eq!(rig.pass().await, 0);

    assert_eq!(rig.row(seq).await.0, "dead");
    assert!(
        rig.delete_rows().await.is_empty(),
        "an undelivered replacement must not delete the previous message"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_delete_is_scheduled_once_after_a_retry() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig
        .message_replacing("<p>новое</p>", vec![71], None)
        .await
        .expect("seq");
    rig.fake.fail_next(TelegramError::Transient("503".into()));

    assert_eq!(rig.pass().await, 0);
    assert!(rig.delete_rows().await.is_empty());

    assert_eq!(rig.pass_after(SECOND * 2).await, 1);
    assert_eq!(rig.row(seq).await.0, "sent");
    let deletes = rig.delete_rows().await;
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert_eq!(deletes[0].3, Some(outbox::replace_key(rig.chat, 71)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replace_delete_key_is_not_duplicated() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    // Заранее поставленная строка с тем же ключом (например, отмена snooze).
    let key = outbox::replace_key(rig.chat, 71);
    let run_at = rig.now + Duration::hours(1);
    let mut conn = rig.pool.acquire().await.expect("conn");
    let existing = outbox::enqueue_at(
        &mut conn,
        rig.chat,
        &Outgoing::Delete {
            message_id: 71,
            cleanup: true,
        },
        Some(&key),
        rig.now,
        run_at,
    )
    .await
    .expect("enqueue")
    .expect("seq");
    drop(conn);

    rig.message_replacing("<p>первое</p>", vec![71], None)
        .await
        .expect("seq");
    assert_eq!(rig.pass().await, 1);
    // Второе сообщение с тем же id замены.
    rig.message_replacing("<p>второе</p>", vec![71], None)
        .await
        .expect("seq");
    assert_eq!(rig.pass_after(SECOND).await, 1);

    let rows: Vec<(i64, DateTime<Utc>)> = sqlx::query_as(
        "SELECT seq, next_attempt_at FROM outbox
         WHERE chat_id = $1 AND kind = 'delete' AND dedupe_key = $2",
    )
    .bind(rig.chat)
    .bind(&key)
    .fetch_all(&db.pool)
    .await
    .expect("rows");
    assert_eq!(
        rows.len(),
        1,
        "a repeated replacement must not add a second delete"
    );
    assert_eq!(rows[0].0, existing);
    assert_eq!(
        (rows[0].1 - run_at).num_milliseconds().abs(),
        0,
        "the pre-existing row keeps its schedule"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_rows_without_replaces_never_schedule_deletion() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);

    // Старая строка, вставленная SQL-ом без поля `replaces`.
    let legacy = rig
        .raw_message(serde_json::json!({"html": "<p>старое</p>", "rich": true}))
        .await;
    let plain = rig.message("<p>обычное</p>", None).await.expect("seq");
    assert!(
        !rig.payload_text(plain).await.contains("replaces"),
        "an empty replaces must not be written to the payload"
    );

    assert_eq!(rig.pass().await, 1);
    assert_eq!(rig.pass_after(SECOND).await, 1);

    assert_eq!(rig.row(legacy).await.0, "sent");
    assert_eq!(rig.row(plain).await.0, "sent");
    assert!(
        rig.delete_rows().await.is_empty(),
        "a message without replaces must not schedule a delete"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_skips_the_id_of_the_new_message_itself() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    // Первая же отправка подделки получает id 1.
    let seq = rig
        .message_replacing("<p>новое</p>", vec![1, 71], None)
        .await
        .expect("seq");

    assert_eq!(rig.pass().await, 1);
    assert_eq!(rig.row(seq).await.3, Some(1));

    let deletes = rig.delete_rows().await;
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert_eq!(deletes[0].3, Some(outbox::replace_key(rig.chat, 71)));
}

/// Дождаться, пока соединение встанет в ожидание блокировки.
async fn wait_for_lock(pool: &PgPool, pid: i32) {
    let wait = async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_stat_activity
                     WHERE pid = $1 AND wait_event_type = 'Lock'
                 )",
            )
            .bind(pid)
            .fetch_one(pool)
            .await
            .expect("pg_stat_activity");
            if waiting {
                break;
            }
            tokio::time::sleep(StdDuration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(StdDuration::from_secs(5), wait)
        .await
        .expect("the transaction must wait for the row lock");
}

/// Исход задачи обновления: результат `enqueue_screen` и коммита.
type UpdateOutcome = (Result<Option<i64>, sqlx::Error>, Result<(), sqlx::Error>);

/// Транзакция доставки, удерживающая строку `outbox`.
type DeliveryTx = sqlx::Transaction<'static, sqlx::Postgres>;

/// Подготовить клинч обновления с доставкой: транзакция доставки захватила
/// строку `in_flight`, а задача обновления ждёт блокировки, ставя новый экран.
///
/// Возвращает транзакцию доставки и задачу обновления. Тест сам выбирает
/// окончание — commit или rollback — и проверяет исход.
async fn screen_update_clash(
    pool: &PgPool,
    in_flight: i64,
    chat: i64,
    now: DateTime<Utc>,
) -> (DeliveryTx, tokio::task::JoinHandle<UpdateOutcome>) {
    let mut delivery_tx = pool.begin().await.expect("delivery transaction");
    sqlx::query("SELECT seq FROM outbox WHERE seq = $1 FOR UPDATE")
        .bind(in_flight)
        .execute(&mut *delivery_tx)
        .await
        .expect("delivery claims the row");

    let mut updating = pool.acquire().await.expect("update connection");
    let update_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *updating)
        .await
        .expect("update pid");
    let update = tokio::spawn(async move {
        let mut update_tx = updating.begin().await.expect("update transaction");
        let enqueued = outbox::enqueue_screen(
            &mut update_tx,
            chat,
            "menu",
            &serde_json::json!({}),
            "new".into(),
            Placement::Visible,
            now,
        )
        .await;
        let committed = update_tx.commit().await;
        (enqueued, committed)
    });
    // Воркер обновлений берёт строки `outbox` раньше `telegram_views`, поэтому
    // он ждёт доставку, не удерживая запись вида.
    wait_for_lock(pool, update_pid).await;

    (delivery_tx, update)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enqueue_and_delivery_take_locks_in_the_same_order() {
    let db = db().await;
    let rig = Rig::new(&db.pool);
    rig.put_view().await;
    let in_flight = rig.screen("old").await;

    let (mut delivery_tx, update) =
        screen_update_clash(&db.pool, in_flight, rig.chat, rig.now).await;

    let written = views::set_message(&mut delivery_tx, rig.chat, 42, false, rig.now).await;
    let delivery_committed = delivery_tx.commit().await;
    written.expect("delivery writes the view without a deadlock");
    delivery_committed.expect("delivery commit");

    let (enqueued, committed) = update.await.expect("update task");
    let seq = enqueued
        .expect("enqueue must not deadlock with the delivery")
        .expect("new screen");
    committed.expect("update commit");

    let status: String = sqlx::query_scalar("SELECT status::text FROM outbox WHERE seq = $1")
        .bind(in_flight)
        .fetch_one(&db.pool)
        .await
        .expect("in-flight row");
    assert_eq!(
        status, "skipped",
        "after the delivery releases the row, the new screen evicts it"
    );
    let pending: Vec<i64> = sqlx::query_scalar(
        "SELECT seq FROM outbox
         WHERE chat_id = $1 AND status = 'pending' AND kind = 'screen'
         ORDER BY seq",
    )
    .bind(rig.chat)
    .fetch_all(&db.pool)
    .await
    .expect("pending screens");
    assert_eq!(pending, vec![seq], "only the new screen waits for delivery");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_screen_held_by_a_rolled_back_delivery_is_still_evicted() {
    let db = db().await;
    let rig = Rig::new(&db.pool);
    rig.put_view().await;
    let in_flight = rig.screen_with("old", Placement::Fresh).await;

    let (delivery_tx, update) = screen_update_clash(&db.pool, in_flight, rig.chat, rig.now).await;

    // Доставка откатилась (например, лимитер не дал слот): строка A осталась
    // `pending`, и новый экран должен её вытеснить, а не обойти.
    delivery_tx.rollback().await.expect("delivery rollback");

    let (enqueued, committed) = update.await.expect("update task");
    let seq = enqueued.expect("enqueue").expect("new screen");
    committed.expect("update commit");

    let status_a: String = sqlx::query_scalar("SELECT status::text FROM outbox WHERE seq = $1")
        .bind(in_flight)
        .fetch_one(&db.pool)
        .await
        .expect("in-flight row");
    assert_eq!(status_a, "skipped", "the rolled-back screen is evicted");
    let pending: Vec<(i64, String)> = sqlx::query_as(
        "SELECT seq, payload->>'placement' FROM outbox
         WHERE chat_id = $1 AND status = 'pending' AND kind = 'screen'
         ORDER BY seq",
    )
    .bind(rig.chat)
    .fetch_all(&db.pool)
    .await
    .expect("pending screens");
    assert_eq!(
        pending,
        vec![(seq, "fresh".to_owned())],
        "only B waits, and it inherits A's placement"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_keyboards_leave_only_the_second_and_delete_the_first() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);

    rig.keyboard("<p>носитель 1</p>").await;
    assert_eq!(rig.pass().await, 1);
    let first = rig.fake.messages(rig.chat)[0].0;

    rig.keyboard("<p>носитель 2</p>").await;
    assert_eq!(rig.pass_after(SECOND).await, 1);
    let second = rig
        .fake
        .messages(rig.chat)
        .last()
        .expect("second carrier")
        .0;
    assert_ne!(first, second);

    // Удаление прежнего ставится в транзакции отметки `sent` и доставляется
    // следующим проходом (кандидаты отбираются один раз за проход).
    assert_eq!(rig.pass().await, 1);

    assert_eq!(
        rig.fake.messages(rig.chat),
        vec![(second, "<p>носитель 2</p>".to_owned())],
        "only the second carrier must stay in the chat"
    );
    let calls = rig.fake.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(matches!(&calls[0], Call::SendKeyboard { id, .. } if *id == first));
    assert!(matches!(&calls[1], Call::SendKeyboard { id, .. } if *id == second));
    assert!(matches!(&calls[2], Call::Delete { id, .. } if *id == first));
    assert_eq!(rig.keyboard_message_id().await, Some(second));

    let deletes = rig.delete_rows().await;
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert_eq!(
        deletes[0].3.as_deref(),
        Some(format!("keyboard:{}:{first}", rig.chat).as_str()),
        "the delete must carry the keyboard dedupe key"
    );
    assert_eq!(rig.row(deletes[0].0).await.0, "sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_buries_the_view_without_touching_the_screen_message() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.screen("<p>экран</p>").await;
    assert_eq!(rig.pass().await, 1);
    let screen_id = rig.view_message().await.expect("screen message");
    assert!(!rig.buried().await);

    rig.keyboard("<p>носитель</p>").await;
    assert_eq!(rig.pass_after(SECOND).await, 1);

    assert!(rig.buried().await, "a delivered carrier must bury the view");
    assert_eq!(
        rig.view_message().await,
        Some(screen_id),
        "the carrier must not touch the screen message id"
    );
    assert!(rig.keyboard_message_id().await.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_without_a_view_row_creates_it_and_the_next_one_replaces_it() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    assert!(rig.keyboard_message_id().await.is_none());

    rig.keyboard("<p>носитель 1</p>").await;
    assert_eq!(rig.pass().await, 1);
    let first = rig.keyboard_message_id().await.expect("carrier id");
    let mut conn = rig.pool.acquire().await.expect("conn");
    let view = views::get(&mut conn, rig.chat)
        .await
        .expect("view")
        .expect("the carrier must create the view row");
    assert_eq!(view.view_key, "unknown");
    assert_eq!(view.message_id, None);
    drop(conn);

    rig.keyboard("<p>носитель 2</p>").await;
    assert_eq!(rig.pass_after(SECOND).await, 1);
    let second = rig.keyboard_message_id().await.expect("second carrier id");
    assert_ne!(first, second);
    assert_eq!(rig.pass().await, 1);

    assert_eq!(rig.keyboard_message_id().await, Some(second));
    assert_eq!(
        rig.fake.messages(rig.chat),
        vec![(second, "<p>носитель 2</p>".to_owned())]
    );
    let deletes = rig.delete_rows().await;
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert_eq!(
        deletes[0].3.as_deref(),
        Some(format!("keyboard:{}:{first}", rig.chat).as_str())
    );
}

/// Замена носителя при видимом экране меню: в очереди носитель, экран `Fresh`,
/// затем `Delete{old}`, поставленный при доставке носителя (seq больше экрана).
/// Возвращает id прежнего носителя и seq его удаления.
///
/// Ошибку отказа удалений вызывающий ставит заранее: удаление якоря экраном
/// `Fresh` молча игнорируется и на исход не влияет.
async fn replaced_carrier_with_visible_menu(rig: &mut Rig) -> (i64, i64) {
    rig.keyboard("<p>носитель 1</p>").await;
    assert_eq!(rig.pass().await, 1);
    let first = rig.keyboard_message_id().await.expect("carrier id");

    // До замены в чате видимый экран меню: вид не засыпан.
    rig.screen_with("<p>меню</p>", Placement::Fresh).await;
    assert_eq!(rig.pass_after(SECOND).await, 1);
    assert!(!rig.buried().await);

    let carrier_seq = rig.keyboard("<p>носитель 2</p>").await;
    let screen_seq = rig.screen_with("<p>меню 2</p>", Placement::Fresh).await;
    // Носитель закапывает вид; экран `Fresh` приходит новым сообщением после
    // носителя и снимает признак.
    assert_eq!(rig.pass_after(SECOND).await, 1);
    assert!(rig.buried().await, "a delivered carrier must bury the view");
    assert_eq!(rig.pass_after(SECOND).await, 1);
    assert!(
        !rig.buried().await,
        "a Fresh screen after the carrier is visible"
    );

    let deletes = rig.delete_rows().await;
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert!(
        carrier_seq < screen_seq && screen_seq < deletes[0].0,
        "queue order must be carrier, screen, Delete{{old}}: {carrier_seq}, {screen_seq}, {}",
        deletes[0].0
    );
    (first, deletes[0].0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undeletable_old_carrier_is_skipped_without_dead_metric() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.fake
        .reject_deletes(Some(TelegramError::MessageUndeletable));
    let (first, delete_seq) = replaced_carrier_with_visible_menu(&mut rig).await;
    let second = rig.keyboard_message_id().await.expect("second carrier id");

    // `Delete{old}` доставляется после экрана: прежний носитель старше 48 часов.
    let before = counter(&tasklerq::metrics::render(), "outbox_dead_total");
    assert_eq!(rig.pass().await, 0);
    let after = counter(&tasklerq::metrics::render(), "outbox_dead_total");
    assert_eq!(
        after, before,
        "an undeletable old carrier is skipped, not a dead-letter"
    );

    assert_eq!(
        rig.row(delete_seq).await,
        (
            "skipped".into(),
            0,
            Some("message_undeletable".into()),
            None
        )
    );
    let deletes = rig.delete_rows().await;
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert_eq!(
        deletes[0].3.as_deref(),
        Some(format!("keyboard:{}:{first}", rig.chat).as_str())
    );
    // Новый носитель работает как обычно, прежний остаётся в истории.
    assert_eq!(rig.keyboard_message_id().await, Some(second));
    // Отказ удаления служебного носителя не закапывает только что показанное
    // меню: следующая навигация правит экран на месте.
    assert!(
        !rig.buried().await,
        "an undeletable old carrier must not bury the shown menu"
    );
    assert_eq!(
        rig.fake.messages(rig.chat).last().expect("menu message").1,
        "<p>меню 2</p>",
        "the menu stays the latest message in the chat"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_carrier_delete_is_dead_without_burying_the_view() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.fake
        .reject_deletes(Some(TelegramError::Transient("503".into())));
    let (_, delete_seq) = replaced_carrier_with_visible_menu(&mut rig).await;

    for _ in 0..MAX_ATTEMPTS {
        rig.pass_after(StdDuration::from_secs(400)).await;
    }

    assert_eq!(rig.row(delete_seq).await.0, "dead");
    assert!(
        !rig.buried().await,
        "a dead old-carrier delete must not bury the shown menu"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permanently_failed_carrier_delete_is_dead_without_burying_the_view() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.fake
        .reject_deletes(Some(TelegramError::BadRequest("bad".into())));
    let (_, delete_seq) = replaced_carrier_with_visible_menu(&mut rig).await;

    assert_eq!(rig.pass().await, 0);

    assert_eq!(
        rig.row(delete_seq).await,
        ("dead".into(), 0, Some("bad_request".into()), None)
    );
    assert!(
        !rig.buried().await,
        "a dead old-carrier delete must not bury the shown menu"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_keyboard_send_keeps_the_carrier_id_and_schedules_no_delete() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.keyboard("<p>носитель 1</p>").await;
    assert_eq!(rig.pass().await, 1);
    let first = rig.keyboard_message_id().await.expect("carrier id");

    rig.fake.fail_next(TelegramError::Transient("503".into()));
    let seq = rig.keyboard("<p>носитель 2</p>").await;
    assert_eq!(rig.pass_after(SECOND).await, 0);
    assert_eq!(rig.row(seq).await.0, "pending");
    assert_eq!(
        rig.keyboard_message_id().await,
        Some(first),
        "a failed send must not move the carrier id"
    );
    assert!(
        rig.delete_rows().await.is_empty(),
        "a failed send must not schedule a delete"
    );

    // Повтор — замена как обычно.
    assert_eq!(rig.pass_after(SECOND * 2).await, 1);
    let second = rig.keyboard_message_id().await.expect("second carrier id");
    assert_ne!(first, second);
    assert_eq!(rig.row(seq).await.0, "sent");
    assert_eq!(rig.pass().await, 1);
    assert_eq!(
        rig.fake.messages(rig.chat),
        vec![(second, "<p>носитель 2</p>".to_owned())]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivered_keyboard_payload_is_redacted() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig.keyboard("<p>носитель</p>").await;

    assert_eq!(rig.pass().await, 1);

    assert_eq!(
        rig.payload_text(seq).await,
        r#"{"redacted": true}"#,
        "the delivered carrier payload must be wiped"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_with_invalid_rows_is_dead_as_invalid_payload() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig
        .raw_keyboard(serde_json::json!({"html": "<p>носитель</p>", "rows": "abc"}))
        .await;

    assert_eq!(rig.pass().await, 0);
    assert_eq!(
        rig.row(seq).await,
        ("dead".into(), 0, Some("invalid_payload".into()), None)
    );
    assert!(
        rig.fake.calls().is_empty(),
        "an invalid keyboard must not be sent: {:?}",
        rig.fake.calls()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_of_current_keyboard_carrier_is_skipped_without_telegram() {
    let _dead = DEAD_METRIC.lock().await;
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    rig.put_view().await;

    rig.keyboard("<p>носитель</p>").await;
    assert_eq!(rig.pass().await, 1);
    let carrier = rig.keyboard_message_id().await.expect("carrier id");

    // Носитель закапывает вид. Сбрасываем признак, чтобы пропуск удаления был
    // виден: вызови он `mark_buried`, `buried` снова стал бы `true`. Сравниваем
    // значение до и после `Delete`, а не с `false` само по себе.
    rig.set_buried(false).await;
    let buried_before = rig.buried().await;
    let before = counter(&tasklerq::metrics::render(), "outbox_dead_total");

    let seq = rig.delete(carrier).await;
    assert_eq!(rig.pass().await, 0);

    assert_eq!(
        rig.row(seq).await,
        ("skipped".into(), 0, Some("keyboard_carrier".into()), None)
    );
    assert_eq!(
        rig.payload_text(seq).await,
        r#"{"redacted": true}"#,
        "the skipped carrier delete payload must be redacted"
    );
    assert!(
        !rig.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == carrier)),
        "Telegram must not be asked to delete the carrier: {:?}",
        rig.fake.calls()
    );
    assert_eq!(
        rig.fake.messages(rig.chat),
        vec![(carrier, "<p>носитель</p>".to_owned())],
        "the carrier must stay in the chat"
    );
    assert_eq!(
        rig.buried().await,
        buried_before,
        "skipping the carrier delete must not bury the view"
    );
    let after = counter(&tasklerq::metrics::render(), "outbox_dead_total");
    assert_eq!(
        after, before,
        "a protected carrier delete is skipped, not a dead-letter"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_of_replaced_carrier_is_not_blocked_by_protection() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);

    rig.keyboard("<p>носитель 1</p>").await;
    assert_eq!(rig.pass().await, 1);
    let first = rig.keyboard_message_id().await.expect("first carrier id");

    rig.keyboard("<p>носитель 2</p>").await;
    assert_eq!(rig.pass_after(SECOND).await, 1);
    let second = rig.keyboard_message_id().await.expect("second carrier id");
    assert_ne!(first, second);

    // К моменту доставки удаления прежнего текущим носителем уже стал второй,
    // поэтому защита не блокирует замену.
    assert_eq!(rig.pass().await, 1);

    let deletes = rig.delete_rows().await;
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert_eq!(rig.row(deletes[0].0).await.0, "sent");
    assert!(
        rig.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == first)),
        "the old carrier must be deleted: {:?}",
        rig.fake.calls()
    );
    assert_eq!(
        rig.fake.messages(rig.chat),
        vec![(second, "<p>носитель 2</p>".to_owned())],
        "only the second carrier must stay in the chat"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_of_regular_message_in_carrier_chat_is_delivered() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);

    rig.keyboard("<p>носитель</p>").await;
    assert_eq!(rig.pass().await, 1);
    let carrier = rig.keyboard_message_id().await.expect("carrier id");

    rig.message("<p>обычное</p>", None).await;
    assert_eq!(rig.pass_after(SECOND).await, 1);
    let other = rig.fake.messages(rig.chat).last().expect("message").0;
    assert_ne!(other, carrier);

    let seq = rig.delete(other).await;
    assert_eq!(rig.pass_after(SECOND).await, 1);

    assert_eq!(rig.row(seq).await.0, "sent");
    assert!(
        rig.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Delete { id, .. } if *id == other)),
        "a non-carrier delete must reach Telegram: {:?}",
        rig.fake.calls()
    );
    assert_eq!(
        rig.fake.messages(rig.chat),
        vec![(carrier, "<p>носитель</p>".to_owned())],
        "only the non-carrier message is removed; the carrier stays"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_scheduled_deletes_skips_the_future_notice_delete() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig
        .notice_delete_at(rig.chat, 77, rig.now + Duration::minutes(10))
        .await;

    let mut conn = db.pool.acquire().await.expect("conn");
    assert_eq!(
        outbox::cancel_scheduled_deletes(&mut conn, rig.chat, 77, rig.now)
            .await
            .expect("cancel"),
        1
    );
    assert_eq!(
        outbox::cancel_scheduled_deletes(&mut conn, rig.chat, 77, rig.now)
            .await
            .expect("cancel again"),
        0,
        "a repeated cancel has nothing left to skip"
    );
    drop(conn);

    assert_eq!(
        rig.row(seq).await,
        ("skipped".into(), 0, Some("cancelled".into()), None)
    );
    assert_eq!(
        rig.payload_text(seq).await,
        r#"{"redacted": true}"#,
        "the cancelled delete payload must be redacted like other skipped rows"
    );

    // После срока отменённое удаление в Telegram не уходит.
    assert_eq!(rig.pass_after(StdDuration::from_secs(11 * 60)).await, 0);
    assert!(
        rig.fake.calls().is_empty(),
        "a cancelled delete must not reach Telegram: {:?}",
        rig.fake.calls()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_scheduled_deletes_leaves_other_messages_and_chats_pending() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let other_chat = next_telegram_id();
    let run_at = rig.now + Duration::minutes(10);
    let cancelled = rig.notice_delete_at(rig.chat, 77, run_at).await;
    let other_message = rig.notice_delete_at(rig.chat, 78, run_at).await;
    let foreign = rig.notice_delete_at(other_chat, 77, run_at).await;

    let mut conn = db.pool.acquire().await.expect("conn");
    assert_eq!(
        outbox::cancel_scheduled_deletes(&mut conn, rig.chat, 77, rig.now)
            .await
            .expect("cancel"),
        1
    );
    drop(conn);

    assert_eq!(rig.row(cancelled).await.0, "skipped");
    assert_eq!(rig.row(other_message).await.0, "pending");
    assert_eq!(rig.row(foreign).await.0, "pending");

    // Проход на now + 11 мин: удаление B и удаление A в чужом чате выполняются.
    assert_eq!(rig.pass_after(StdDuration::from_secs(11 * 60)).await, 1);
    let mut other_worker =
        OutboxWorker::new(db.pool.clone(), rig.fake.clone()).only_chat(other_chat);
    assert_eq!(
        other_worker
            .run_once(rig.now, rig.clock)
            .await
            .expect("other chat pass"),
        1
    );
    assert_eq!(rig.row(other_message).await.0, "sent");
    assert_eq!(rig.row(foreign).await.0, "sent");

    let calls = rig.fake.calls();
    assert!(
        calls.iter().any(
            |call| matches!(call, Call::Delete { chat, id } if *chat == rig.chat && *id == 78)
        ),
        "message B of the same chat must still be deleted: {calls:?}"
    );
    assert!(
        calls.iter().any(
            |call| matches!(call, Call::Delete { chat, id } if *chat == other_chat && *id == 77)
        ),
        "message A of another chat must still be deleted: {calls:?}"
    );
    assert!(
        !calls.iter().any(
            |call| matches!(call, Call::Delete { chat, id } if *chat == rig.chat && *id == 77)
        ),
        "the cancelled delete must not reach Telegram: {calls:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_scheduled_deletes_does_not_touch_due_rows() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    // Строка уже наступила: next_attempt_at == now.
    let seq = rig.notice_delete_at(rig.chat, 77, rig.now).await;

    let mut conn = db.pool.acquire().await.expect("conn");
    assert_eq!(
        outbox::cancel_scheduled_deletes(&mut conn, rig.chat, 77, rig.now)
            .await
            .expect("cancel"),
        0,
        "a due row is already being delivered and must not be cancelled"
    );
    drop(conn);

    assert_eq!(rig.row(seq).await.0, "pending");
    assert_eq!(rig.pass().await, 1);
    assert_eq!(rig.row(seq).await.0, "sent");
    assert_eq!(
        rig.fake.calls(),
        vec![Call::Delete {
            chat: rig.chat,
            id: 77
        }]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_scheduled_deletes_ignores_regular_delete_keys() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    // Обычное удаление того же сообщения с другим ключом, тоже будущее.
    let key = format!("delete:{}:77", rig.chat);
    let mut conn = db.pool.acquire().await.expect("conn");
    let seq = outbox::enqueue_at(
        &mut conn,
        rig.chat,
        &Outgoing::Delete {
            message_id: 77,
            cleanup: false,
        },
        Some(&key),
        rig.now,
        rig.now + Duration::minutes(10),
    )
    .await
    .expect("enqueue")
    .expect("seq");
    assert_eq!(
        outbox::cancel_scheduled_deletes(&mut conn, rig.chat, 77, rig.now)
            .await
            .expect("cancel"),
        0,
        "only notice-expire deletes are cancellable"
    );
    drop(conn);

    assert_eq!(rig.row(seq).await.0, "pending");
    assert_eq!(rig.pass_after(StdDuration::from_secs(11 * 60)).await, 1);
    assert_eq!(rig.row(seq).await.0, "sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_scheduled_deletes_prefix_does_not_match_longer_ids() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let seq = rig
        .notice_delete_at(rig.chat, 123, rig.now + Duration::minutes(10))
        .await;

    let mut conn = db.pool.acquire().await.expect("conn");
    assert_eq!(
        outbox::cancel_scheduled_deletes(&mut conn, rig.chat, 12, rig.now)
            .await
            .expect("cancel"),
        0,
        "cancelling message 12 must not touch message 123"
    );
    drop(conn);

    assert_eq!(rig.row(seq).await.0, "pending");
    assert_eq!(rig.pass_after(StdDuration::from_secs(11 * 60)).await, 1);
    assert_eq!(rig.row(seq).await.0, "sent");
    assert_eq!(
        rig.fake.calls(),
        vec![Call::Delete {
            chat: rig.chat,
            id: 123
        }]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn has_pending_keyboard_detects_only_pending_keyboard_for_the_chat() {
    let db = db().await;
    let mut rig = Rig::new(&db.pool);
    let other = Rig::new(&db.pool);

    // Пустой outbox -> false.
    let mut conn = db.pool.acquire().await.expect("conn");
    assert!(
        !outbox::has_pending_keyboard(&mut conn, rig.chat)
            .await
            .expect("empty outbox")
    );
    drop(conn);

    // Ожидающие не-keyboard строки этого чата -> false.
    rig.screen("<p>экран</p>").await;
    rig.message("<p>сообщение</p>", None).await;
    let mut conn = db.pool.acquire().await.expect("conn");
    assert!(
        !outbox::has_pending_keyboard(&mut conn, rig.chat)
            .await
            .expect("non-keyboard pending")
    );
    drop(conn);

    // Ожидающий keyboard другого чата -> false для rig, true для other.
    other.keyboard("носитель другого чата").await;
    let mut conn = db.pool.acquire().await.expect("conn");
    assert!(
        !outbox::has_pending_keyboard(&mut conn, rig.chat)
            .await
            .expect("other chat pending keyboard")
    );
    assert!(
        outbox::has_pending_keyboard(&mut conn, other.chat)
            .await
            .expect("other chat sees its own pending keyboard")
    );
    drop(conn);

    // Ожидающий keyboard этого чата -> true.
    let seq = rig.keyboard("носитель").await;
    let mut conn = db.pool.acquire().await.expect("conn");
    assert!(
        outbox::has_pending_keyboard(&mut conn, rig.chat)
            .await
            .expect("own pending keyboard")
    );
    drop(conn);

    // После доставки всех строк (status = 'sent') -> false.
    while rig.pass_after(SECOND).await > 0 {}
    assert_eq!(rig.row(seq).await.0, "sent");
    let mut conn = db.pool.acquire().await.expect("conn");
    assert!(
        !outbox::has_pending_keyboard(&mut conn, rig.chat)
            .await
            .expect("sent keyboard is no longer pending")
    );
}
