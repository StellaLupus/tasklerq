//! Ручной выпуск отложенных тихими часами уведомлений из настроек.

use crate::support;

use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use support::notifications::*;
use support::telegram::{Call, Harness, buttons};
use tasklerq::domain::models::ItemPriority;
use tasklerq::domain::settings::NotificationSettings;
use tasklerq::jobs::digest::digest_occurrence_key;
use tasklerq::jobs::release::{
    ReconcileKind, SettingsSnapshot, commit_settings_reconcile, prepare_settings_reconcile,
    reconcile_settings_change,
};
use tasklerq::storage::repositories::notifications as notifications_repo;
use tasklerq::telegram::outbox::OutboxWorker;
use uuid::Uuid;

/// Последняя строка outbox чата — отметка перед действием.
async fn outbox_seq_before(bot: &Harness) -> i64 {
    sqlx::query_scalar("SELECT coalesce(max(seq), 0) FROM outbox WHERE chat_id = $1")
        .bind(bot.chat)
        .fetch_one(&bot.pool)
        .await
        .expect("outbox seq")
}

/// После `seq_before` не должно появиться ни одной строки вида `message`:
/// уведомление выпускается именно этим видом, а экран — строкой `screen`.
///
/// Экран настроек после кнопки на засыпанном якоре правится на месте
/// (`in_place`) и остаётся засыпанным, поэтому ответ формы приходит новым
/// экраном. Это не выпуск отложенного snooze.
async fn assert_no_notification_sent(bot: &Harness, seq_before: i64, message: &str) {
    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT kind::text FROM outbox
         WHERE chat_id = $1 AND seq > $2 AND kind = 'message'
         ORDER BY seq",
    )
    .bind(bot.chat)
    .bind(seq_before)
    .fetch_all(&bot.pool)
    .await
    .expect("outbox kinds");
    assert!(kinds.is_empty(), "{message}: {kinds:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabling_quiet_hours_releases_three_notifications_and_the_digest() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 6, 0);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, true).await;

    let due = local_utc(moscow, day, 9, 0);
    let release_at = local_utc(moscow, day, 8, 0);
    for title in ["Первая", "Вторая", "Третья"] {
        let item = create_task(&db.pool, &household, title, due, None).await;
        deferred_reminder(&db.pool, &household, item.id, due, release_at).await;
    }
    insert_digest_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        &digest_occurrence_key(day),
        release_at,
        true,
    )
    .await;

    open_notifications(&mut bot).await;
    bot.press_after("🌙 Тихие часы", "Выкл").await;

    let screen = bot.screen();
    assert!(screen.contains("Тихие часы выключены"), "{screen}");
    assert!(screen.contains("Накопилось 3 уведомления"), "{screen}");

    let messages = bot.fake.messages(bot.chat);
    let (batch_id, batch) = messages
        .iter()
        .find(|(_, html)| html.contains("Пока были тихие часы"))
        .expect("batch message");
    assert_eq!(block_count(batch, "⏰ напоминание"), 3, "{batch}");
    let (digest_id, _) = messages
        .iter()
        .find(|(_, html)| html.contains("Доброе утро"))
        .expect("digest message");
    let (screen_id, _) = bot.active();

    // Порядок в outbox, а не по id сообщений: экран должен попасть в очередь
    // раньше сводного, даже если он правит уже существующее сообщение.
    let seq = |kind: &'static str, message_id: i64| {
        let pool = db.pool.clone();
        let chat = bot.chat;
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT max(seq) FROM outbox
                 WHERE chat_id = $1 AND kind = $2::outbox_kind AND message_id = $3",
            )
            .bind(chat)
            .bind(kind)
            .bind(message_id)
            .fetch_one(&pool)
            .await
            .expect("outbox seq")
        }
    };
    let screen_seq = seq("screen", screen_id).await;
    let batch_seq = seq("message", *batch_id).await;
    let digest_seq = seq("message", *digest_id).await;
    assert!(
        screen_seq < batch_seq,
        "screen before batch: {screen_seq} < {batch_seq}"
    );
    assert!(
        batch_seq < digest_seq,
        "batch before digest: {batch_seq} < {digest_seq}"
    );

    let sent_before = bot.fake.sent().len();
    let stats = tick_and_deliver(&mut bot, &db.pool, release_at).await;
    assert_eq!(stats.delivered, 0, "{stats:?}");
    assert_eq!(
        bot.fake.sent().len(),
        sent_before,
        "nothing else should be sent at the fixed release time"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_deferred_notification_is_released_as_an_ordinary_message() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 6, 0);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, false).await;

    let due = local_utc(moscow, day, 9, 0);
    let release_at = local_utc(moscow, day, 8, 0);
    let item = create_task(&db.pool, &household, "Одно напоминание", due, None).await;
    deferred_reminder(&db.pool, &household, item.id, due, release_at).await;

    open_notifications(&mut bot).await;
    bot.press_after("🌙 Тихие часы", "Выкл").await;

    let screen = bot.screen();
    assert!(screen.contains("Накопилось 1 уведомление"), "{screen}");
    let (_, notice) = bot.latest();
    assert!(notice.contains("Одно напоминание"), "{notice}");
    assert!(!notice.contains("Пока были тихие часы"), "{notice}");
    let labels: Vec<String> = buttons(&notice)
        .into_iter()
        .map(|(label, _)| label)
        .collect();
    for label in ["Выполнено", "😴 1 ч", "Открыть"] {
        assert!(
            labels.iter().any(|item| item.contains(label)),
            "{label}: {labels:?}"
        );
    }

    // Повторное включение и выключение не выпускает уведомление снова. Кнопки
    // нажаты на самом якоре, поэтому после 2.3 экран правится на месте
    // (`in_place`) и новых сообщений нет даже при `buried = true`.
    let sent_after_release = bot.fake.sent().len();
    bot.press_after("🌙 Тихие часы", "Вкл").await;
    bot.press_after("🌙 Тихие часы", "Выкл").await;
    assert_eq!(
        bot.fake.sent().len(),
        sent_after_release,
        "repeated toggling must not send anything, including another notification"
    );
    assert!(!bot.screen().contains("Накопилось"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabling_quiet_hours_with_nothing_deferred_sends_no_notice() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 6, 0);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, false).await;

    open_notifications(&mut bot).await;
    let sent_before = bot.fake.sent().len();
    bot.press_after("🌙 Тихие часы", "Выкл").await;

    assert!(!bot.screen().contains("Накопилось"));
    assert_eq!(bot.fake.sent().len(), sent_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_quiet_end_earlier_releases_deferred_immediately() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 6, 0);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, false).await;

    let due = local_utc(moscow, day, 9, 0);
    let release_at = local_utc(moscow, day, 8, 0);
    for title in ["Первая", "Вторая"] {
        let item = create_task(&db.pool, &household, title, due, None).await;
        deferred_reminder(&db.pool, &household, item.id, due, release_at).await;
    }

    open_notifications(&mut bot).await;
    bot.press("Настроить тихие часы").await;
    bot.press("Конец тихих").await;
    bot.text("05:00").await;

    let screen = bot.screen();
    assert!(screen.contains("Тихие часы: 22:00–05:00"), "{screen}");
    assert!(screen.contains("Накопилось 2 уведомления"), "{screen}");
    let messages = bot.fake.messages(bot.chat);
    let batch = messages
        .iter()
        .find(|(_, html)| html.contains("Пока были тихие часы"))
        .expect("batch message");
    assert_eq!(block_count(&batch.1, "⏰ напоминание"), 2, "{}", batch.1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_quiet_end_later_keeps_deferred_until_the_new_end() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 6, 0);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, false).await;

    let due = local_utc(moscow, day, 10, 0);
    let release_at = local_utc(moscow, day, 8, 0);
    for title in ["Первая", "Вторая"] {
        let item = create_task(&db.pool, &household, title, due, None).await;
        deferred_reminder(&db.pool, &household, item.id, due, release_at).await;
    }
    // Групповой snooze ждёт своего срока и не переносится вместе с тихими часами.
    let grouped = create_task(&db.pool, &household, "Групповой", due, None).await;
    let grouped_at = local_utc(moscow, day, 10, 0);
    sqlx::query(
        "INSERT INTO notification_deliveries (
             id, household_id, user_id, item_id, occurrence_key, kind,
             status, scheduled_at, deferred, batched, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, 'snooze', 'pending', $6, false, true, $6, $6)",
    )
    .bind(Uuid::now_v7())
    .bind(household.household_id)
    .bind(household.owner_id)
    .bind(grouped.id)
    .bind(format!("snooze:{}", grouped_at.timestamp()))
    .bind(grouped_at)
    .execute(&db.pool)
    .await
    .expect("grouped snooze");

    open_notifications(&mut bot).await;
    bot.press("Настроить тихие часы").await;
    let sent_before = bot.fake.sent().len();
    bot.press("Конец тихих").await;
    bot.text("09:00").await;

    assert!(!bot.screen().contains("Накопилось"));
    assert_eq!(bot.fake.sent().len(), sent_before);
    let scheduled: Vec<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT scheduled_at FROM notification_deliveries
         WHERE status = 'pending' AND deferred ORDER BY scheduled_at",
    )
    .fetch_all(&db.pool)
    .await
    .expect("scheduled");
    assert_eq!(scheduled.len(), 2, "{scheduled:?}");
    assert!(
        scheduled
            .iter()
            .all(|at| *at == local_utc(moscow, day, 9, 0)),
        "{scheduled:?}"
    );
    let grouped_scheduled: DateTime<Utc> = sqlx::query_scalar(
        "SELECT scheduled_at FROM notification_deliveries
         WHERE item_id = $1 AND kind = 'snooze' AND status = 'pending'",
    )
    .bind(grouped.id)
    .fetch_one(&db.pool)
    .await
    .expect("grouped snooze time");
    assert_eq!(grouped_scheduled, grouped_at);

    assert_eq!(
        tick_and_deliver(&mut bot, &db.pool, local_utc(moscow, day, 8, 0))
            .await
            .delivered,
        0
    );
    assert_eq!(
        tick_and_deliver(&mut bot, &db.pool, local_utc(moscow, day, 9, 0))
            .await
            .delivered,
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timezone_change_that_leaves_quiet_hours_releases_deferred() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 6, 0);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, false).await;

    let due = local_utc(moscow, day, 9, 0);
    let release_at = local_utc(moscow, day, 8, 0);
    for title in ["Первая", "Вторая"] {
        let item = create_task(&db.pool, &household, title, due, None).await;
        deferred_reminder(&db.pool, &household, item.id, due, release_at).await;
    }

    bot.press("Настройки").await;
    bot.press("Профиль").await;
    bot.press("Часовой пояс").await;
    // 06:00 в Москве — 13:00 во Владивостоке: по новым настройкам уже не тихо.
    bot.press("Asia/Vladivostok").await;

    let screen = bot.screen();
    assert!(screen.contains("Часовой пояс обновлён"), "{screen}");
    assert!(screen.contains("Накопилось 2 уведомления"), "{screen}");
    let messages = bot.fake.messages(bot.chat);
    let batch = messages
        .iter()
        .find(|(_, html)| html.contains("Пока были тихие часы"))
        .expect("batch message");
    assert_eq!(block_count(&batch.1, "⏰ напоминание"), 2, "{}", batch.1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_release_does_not_touch_another_participant() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 6, 0);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, false).await;

    let extra_id = Uuid::now_v7();
    let extra_chat = support::next_telegram_id();
    sqlx::query(
        "INSERT INTO users (
             id, household_id, telegram_user_id, telegram_chat_id, display_name,
             role, settings, created_at, updated_at
         )
         VALUES ($1, $2, $3, $3, 'Второй', 'member', '{}'::jsonb, now(), now())",
    )
    .bind(extra_id)
    .bind(household.household_id)
    .bind(extra_chat)
    .execute(&db.pool)
    .await
    .expect("extra member");

    let due = local_utc(moscow, day, 9, 0);
    let release_at = local_utc(moscow, day, 8, 0);
    let owner_item = create_task(&db.pool, &household, "Владельца", due, None).await;
    let extra_item = create_task(&db.pool, &household, "Второго", due, None).await;
    deferred_reminder(&db.pool, &household, owner_item.id, due, release_at).await;
    insert_delivery(
        &db.pool,
        household.household_id,
        extra_id,
        extra_item.id,
        "reminder",
        &tasklerq::jobs::scheduler::occurrence_key(due),
        release_at,
        true,
    )
    .await;

    open_notifications(&mut bot).await;
    bot.press_after("🌙 Тихие часы", "Выкл").await;

    assert!(bot.screen().contains("Накопилось 1 уведомление"));
    assert!(
        outbox_messages(&db.pool, extra_chat).await.is_empty(),
        "another participant must keep their deferred notification"
    );
    let extra_pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_deliveries
         WHERE user_id = $1 AND status = 'pending' AND deferred",
    )
    .bind(extra_id)
    .fetch_one(&db.pool)
    .await
    .expect("extra pending");
    assert_eq!(extra_pending, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_release_waits_for_the_scheduler_recipient_lock() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 6, 0);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, false).await;

    let due = local_utc(moscow, day, 9, 0);
    let release_at = local_utc(moscow, day, 8, 0);
    for title in ["Первая", "Вторая"] {
        let item = create_task(&db.pool, &household, title, due, None).await;
        deferred_reminder(&db.pool, &household, item.id, due, release_at).await;
    }

    let key = i64::from_be_bytes(
        household.owner_id.as_bytes()[8..]
            .try_into()
            .expect("eight bytes"),
    );
    let mut holder = db.pool.acquire().await.expect("holder connection");
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(key)
        .fetch_one(&mut *holder)
        .await
        .expect("lock");
    assert!(locked);

    open_notifications(&mut bot).await;
    let chat = bot.chat;
    let fake = bot.fake.clone();
    let sent_before = fake.sent().len();
    let mut press = Box::pin(bot.press_after("🌙 Тихие часы", "Выкл"));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), &mut press)
            .await
            .is_err(),
        "manual release must wait for the recipient lock instead of skipping"
    );
    assert_eq!(fake.sent().len(), sent_before);
    assert!(
        fake.messages(chat)
            .iter()
            .all(|(_, html)| !html.contains("Накопилось"))
    );

    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .execute(&mut *holder)
        .await
        .expect("unlock");
    press.await;

    assert!(
        bot.screen().contains("Накопилось 2 уведомления"),
        "{}",
        bot.screen()
    );
    let messages = bot.fake.messages(bot.chat);
    assert_eq!(
        messages
            .iter()
            .filter(|(_, html)| html.contains("Пока были тихие часы"))
            .count(),
        1,
        "the manual release sends exactly one batch"
    );

    // Планировщик уже не находит отложенных записей: дубля нет.
    assert_eq!(
        tick_and_deliver(&mut bot, &db.pool, release_at)
            .await
            .delivered,
        0
    );
    let messages = bot.fake.messages(bot.chat);
    assert_eq!(
        messages
            .iter()
            .filter(|(_, html)| html.contains("Пока были тихие часы"))
            .count(),
        1,
        "the scheduler must not send the batch a second time"
    );
}

/// Snooze из блока сводного, срок которого ещё не наступил, не выпускается
/// раньше этого срока, даже если выключение тихих часов освобождает отложенные.
async fn snooze_not_released_before_its_own_time(move_quiet_start: bool) {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 21, 30);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, false).await;

    let due = local_utc(moscow, day, 23, 0);
    for title in ["Первая", "Вторая"] {
        let item = create_task(&db.pool, &household, title, due, None).await;
        deferred_reminder(&db.pool, &household, item.id, due, at).await;
    }

    tick_and_deliver(&mut bot, &db.pool, at).await;
    let (message_id, html) = bot.latest();
    let snooze = button_of(&html, "На час");
    bot.press_data(&snooze, message_id).await;
    let snoozed_at = local_utc(moscow, day, 22, 30);
    let delivery_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM notification_deliveries
         WHERE kind = 'snooze' AND status = 'pending'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("snooze delivery");

    // 21:40: срок snooze (22:30) попал в тихие часы — общее правило переносит
    // его на 08:00 и помечает отложенным тихими часами.
    let morning = local_utc(moscow, day + Duration::days(1), 8, 0);
    tick_and_deliver(&mut bot, &db.pool, at + Duration::minutes(10)).await;
    let (scheduled_at, deferred): (DateTime<Utc>, bool) =
        sqlx::query_as("SELECT scheduled_at, deferred FROM notification_deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_one(&db.pool)
            .await
            .expect("deferred snooze");
    assert_eq!(scheduled_at, morning);
    assert!(deferred);

    // 21:50: тихие часы больше не действуют, но собственный срок snooze ещё
    // впереди — ручной выпуск не должен его ускорять.
    bot.advance(local_utc(moscow, day, 21, 50) - bot.now);
    open_notifications(&mut bot).await;
    let seq_before = outbox_seq_before(&bot).await;
    if move_quiet_start {
        bot.press("Настроить тихие часы").await;
        bot.press("Начало тихих").await;
        bot.text("23:00").await;
    } else {
        bot.press_after("🌙 Тихие часы", "Выкл").await;
    }

    assert!(!bot.screen().contains("Накопилось"), "{}", bot.screen());
    assert_no_notification_sent(
        &bot,
        seq_before,
        "snooze must not be released before its own time",
    )
    .await;
    let (scheduled_at, deferred): (DateTime<Utc>, bool) =
        sqlx::query_as("SELECT scheduled_at, deferred FROM notification_deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_one(&db.pool)
            .await
            .expect("restored snooze");
    assert_eq!(scheduled_at, snoozed_at);
    assert!(!deferred);

    // 22:30: срок наступил — snooze приходит обычным сообщением.
    assert_eq!(
        tick_and_deliver(&mut bot, &db.pool, snoozed_at)
            .await
            .delivered,
        1
    );
    let (_, next) = bot.latest();
    assert!(!next.contains("Пока были тихие часы"), "{next}");
    assert!(next.contains("Пора"), "{next}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabling_quiet_hours_does_not_release_a_snooze_early() {
    snooze_not_released_before_its_own_time(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_quiet_start_later_does_not_release_a_snooze_early() {
    snooze_not_released_before_its_own_time(true).await;
}

/// Сокращение тихих часов не выпускает snooze раньше его собственного срока:
/// запись возвращается к своему сроку и снимает признак отложенности.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shortening_quiet_hours_does_not_release_a_snooze_early() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 21, 30);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, false).await;

    let due = local_utc(moscow, day, 23, 0);
    for title in ["Первая", "Вторая"] {
        let item = create_task(&db.pool, &household, title, due, None).await;
        deferred_reminder(&db.pool, &household, item.id, due, at).await;
    }

    tick_and_deliver(&mut bot, &db.pool, at).await;
    let (message_id, html) = bot.latest();
    let snooze = button_of(&html, "На час");
    bot.press_data(&snooze, message_id).await;
    let snoozed_at = local_utc(moscow, day, 22, 30);
    let delivery_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM notification_deliveries
         WHERE kind = 'snooze' AND status = 'pending'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("snooze delivery");

    // 21:40: срок snooze (22:30) попал в тихие часы — общее правило переносит
    // его на 08:00 и помечает отложенным тихими часами.
    let morning = local_utc(moscow, day + Duration::days(1), 8, 0);
    tick_and_deliver(&mut bot, &db.pool, at + Duration::minutes(10)).await;
    let (scheduled_at, deferred): (DateTime<Utc>, bool) =
        sqlx::query_as("SELECT scheduled_at, deferred FROM notification_deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_one(&db.pool)
            .await
            .expect("deferred snooze");
    assert_eq!(scheduled_at, morning);
    assert!(deferred);

    // 21:50: тихие часы меняют на 21:00–22:00. Всё ещё тихо, ручного выпуска
    // нет, но snooze со сроком 22:30 не должен переехать на конец интервала.
    bot.advance(local_utc(moscow, day, 21, 50) - bot.now);
    open_notifications(&mut bot).await;
    bot.press("Настроить тихие часы").await;
    let seq_before = outbox_seq_before(&bot).await;
    bot.press("Начало тихих").await;
    bot.text("21:00").await;
    bot.press("Конец тихих").await;
    bot.text("22:00").await;

    assert!(!bot.screen().contains("Накопилось"), "{}", bot.screen());
    assert_no_notification_sent(
        &bot,
        seq_before,
        "snooze must not be sent before its own time",
    )
    .await;
    let (scheduled_at, deferred): (DateTime<Utc>, bool) =
        sqlx::query_as("SELECT scheduled_at, deferred FROM notification_deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_one(&db.pool)
            .await
            .expect("restored snooze");
    assert_eq!(scheduled_at, snoozed_at);
    assert!(!deferred);

    // 22:00: конец тихого интервала ничего не выпускает — snooze ещё ждёт.
    assert_eq!(
        tick_and_deliver(&mut bot, &db.pool, local_utc(moscow, day, 22, 0))
            .await
            .delivered,
        0
    );
    // 22:30: срок наступил — snooze приходит обычным сообщением.
    assert_eq!(
        tick_and_deliver(&mut bot, &db.pool, snoozed_at)
            .await
            .delivered,
        1
    );
    let (_, next) = bot.latest();
    assert!(!next.contains("Пока были тихие часы"), "{next}");
    assert!(next.contains("Пора"), "{next}");
}

/// Snooze, собственный срок которого попадает в новый тихий интервал, ждёт
/// конца интервала, а не уходит раньше своего срока.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snooze_inside_the_new_quiet_interval_waits_for_its_end() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 21, 50);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, false).await;

    let due = local_utc(moscow, day, 23, 0);
    let item = create_task(&db.pool, &household, "Отложенная", due, None).await;
    let snoozed_at = local_utc(moscow, day, 21, 55);
    let morning = local_utc(moscow, day + Duration::days(1), 8, 0);
    let delivery_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        item.id,
        "snooze",
        &format!("snooze:{}", snoozed_at.timestamp()),
        morning,
        true,
    )
    .await;

    // 21:50–22:00: тихие часы сокращаются, срок snooze (21:55) внутри нового
    // интервала — он ждёт конца, но не раньше своего срока.
    open_notifications(&mut bot).await;
    bot.press("Настроить тихие часы").await;
    bot.press("Начало тихих").await;
    bot.text("21:00").await;
    bot.press("Конец тихих").await;
    bot.text("22:00").await;

    let (scheduled_at, deferred): (DateTime<Utc>, bool) =
        sqlx::query_as("SELECT scheduled_at, deferred FROM notification_deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_one(&db.pool)
            .await
            .expect("postponed snooze");
    assert_eq!(scheduled_at, local_utc(moscow, day, 22, 0));
    assert!(deferred);

    // 22:00: конец интервала наступил — snooze приходит.
    assert_eq!(
        tick_and_deliver(&mut bot, &db.pool, local_utc(moscow, day, 21, 59))
            .await
            .delivered,
        0
    );
    assert_eq!(
        tick_and_deliver(&mut bot, &db.pool, local_utc(moscow, day, 22, 0))
            .await
            .delivered,
        1
    );
}

/// Ручной выпуск смешанного набора: два обычных отложенных уходят одним
/// сводным, а snooze с будущим сроком возвращается к своему сроку и приходит
/// тогда, когда должен.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_release_sends_deferred_as_one_batch_and_restores_a_future_snooze() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 21, 50);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, false).await;

    let due = local_utc(moscow, day, 23, 0);
    let morning = local_utc(moscow, day + Duration::days(1), 8, 0);
    let mut items = Vec::new();
    for title in ["Первая", "Вторая"] {
        let item = create_task(&db.pool, &household, title, due, None).await;
        deferred_reminder(&db.pool, &household, item.id, due, morning).await;
        items.push(item);
    }
    let snoozed_at = local_utc(moscow, day, 22, 30);
    let snooze_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        items[0].id,
        "snooze",
        &format!("snooze:{}", snoozed_at.timestamp()),
        morning,
        true,
    )
    .await;

    open_notifications(&mut bot).await;
    let sent_before = bot.fake.sent().len();
    bot.press_after("🌙 Тихие часы", "Выкл").await;

    let screen = bot.screen();
    assert!(screen.contains("Накопилось 2 уведомления"), "{screen}");
    let messages = bot.fake.messages(bot.chat);
    let batches: Vec<&(i64, String)> = messages
        .iter()
        .filter(|(_, html)| html.contains("Пока были тихие часы"))
        .collect();
    assert_eq!(batches.len(), 1, "manual release sends exactly one batch");
    let (_, batch) = batches[0];
    assert_eq!(block_count(batch, "⏰ напоминание"), 2, "{batch}");
    assert_eq!(block_count(batch, "😴 отложенное"), 0, "{batch}");
    assert!(
        bot.fake.sent().len() > sent_before,
        "the batch and the screen must be queued"
    );

    let (scheduled_at, deferred): (DateTime<Utc>, bool) =
        sqlx::query_as("SELECT scheduled_at, deferred FROM notification_deliveries WHERE id = $1")
            .bind(snooze_id)
            .fetch_one(&db.pool)
            .await
            .expect("restored snooze");
    assert_eq!(scheduled_at, snoozed_at);
    assert!(!deferred);

    // В 22:30 snooze приходит обычным сообщением, сводное не повторяется.
    assert_eq!(
        tick_and_deliver(&mut bot, &db.pool, snoozed_at)
            .await
            .delivered,
        1
    );
    let (_, next) = bot.latest();
    assert!(!next.contains("Пока были тихие часы"), "{next}");
    assert!(next.contains("Пора"), "{next}");
    let messages = bot.fake.messages(bot.chat);
    assert_eq!(
        messages
            .iter()
            .filter(|(_, html)| html.contains("Пока были тихие часы"))
            .count(),
        1,
        "the batch must not be sent again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_release_sends_nothing_when_the_scheduler_already_delivered() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 6, 0);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, false).await;

    let due = local_utc(moscow, day, 9, 0);
    let release_at = local_utc(moscow, day, 8, 0);
    for title in ["Первая", "Вторая"] {
        let item = create_task(&db.pool, &household, title, due, None).await;
        deferred_reminder(&db.pool, &household, item.id, due, release_at).await;
    }

    let key = i64::from_be_bytes(
        household.owner_id.as_bytes()[8..]
            .try_into()
            .expect("eight bytes"),
    );
    let mut holder = db.pool.acquire().await.expect("holder connection");
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(key)
        .fetch_one(&mut *holder)
        .await
        .expect("lock");
    assert!(locked);

    open_notifications(&mut bot).await;
    let chat = bot.chat;
    let fake = bot.fake.clone();
    let sent_before = fake.sent().len();
    let mut press = Box::pin(bot.press_after("🌙 Тихие часы", "Выкл"));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), &mut press)
            .await
            .is_err(),
        "manual release must wait for the recipient lock"
    );

    // Пока ручной выпуск ждёт, планировщик успел доставить записи.
    sqlx::query(
        "UPDATE notification_deliveries
         SET status = 'sent', updated_at = now()
         WHERE user_id = $1 AND status = 'pending' AND deferred",
    )
    .bind(household.owner_id)
    .execute(&db.pool)
    .await
    .expect("scheduler delivery");

    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .execute(&mut *holder)
        .await
        .expect("unlock");
    press.await;

    assert!(!bot.screen().contains("Накопилось"), "{}", bot.screen());
    assert_eq!(fake.sent().len(), sent_before, "nothing should be sent");
    assert!(
        fake.messages(chat)
            .iter()
            .all(|(_, html)| !html.contains("Пока были тихие часы")),
        "manual release must not send a duplicate batch"
    );
}

/// Payload последней сводки чата в outbox.
async fn latest_digest_payload(bot: &Harness) -> serde_json::Value {
    sqlx::query_scalar(
        "SELECT payload FROM outbox
         WHERE chat_id = $1 AND kind = 'message' AND dedupe_key LIKE 'notification:digest:%'
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(bot.chat)
    .fetch_one(&bot.pool)
    .await
    .expect("digest payload")
}

/// Строки удаления с ключом замены: статус, ключ и payload.
async fn replace_delete_rows(bot: &Harness) -> Vec<(String, String, serde_json::Value)> {
    sqlx::query_as(
        "SELECT status::text, dedupe_key, payload FROM outbox
         WHERE chat_id = $1 AND kind = 'delete' AND dedupe_key LIKE 'replace:%'
         ORDER BY seq",
    )
    .bind(bot.chat)
    .fetch_all(&bot.pool)
    .await
    .expect("replace delete rows")
}

/// Есть ли среди вызовов фейка удаление данного сообщения.
fn deleted(bot: &Harness, message_id: i64) -> bool {
    bot.fake.calls().iter().any(
        |call| matches!(call, Call::Delete { chat, id } if *chat == bot.chat && *id == message_id),
    )
}

/// Живые сообщения сводки чата по версии фейка.
fn alive_digests(bot: &Harness) -> Vec<(i64, String)> {
    bot.fake
        .messages(bot.chat)
        .into_iter()
        .filter(|(_, html)| html.contains("Доброе утро"))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manually_released_digest_replaces_the_previous_one() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let yesterday = day - Duration::days(1);
    quiet_settings(&db.pool, household.owner_id, true).await;

    // Вчерашняя сводка доставлена после конца тихих часов.
    let d1_at = local_utc(moscow, yesterday, 9, 0);
    bot.freeze_at(d1_at);
    let stats = scheduler(&db.pool)
        .tick(d1_at)
        .await
        .expect("yesterday tick");
    assert_eq!(stats.delivered, 1, "{stats:?}");
    bot.deliver().await;
    let (d1, html) = bot.latest();
    assert!(html.contains("Доброе утро"), "{html}");

    // Сегодняшняя сводка отложена тихими часами на 08:00.
    let release_at = local_utc(moscow, day, 8, 0);
    insert_digest_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        &digest_occurrence_key(day),
        release_at,
        true,
    )
    .await;

    // Ручной выпуск в 06:00, внутри тихих часов: обновление обработано,
    // исходящие ещё не доставлены.
    bot.advance(local_utc(moscow, day, 6, 0) - bot.now);
    open_notifications(&mut bot).await;
    let screen = bot.screen();
    let start = screen.find("🌙 Тихие часы").expect("quiet hours block");
    let toggle = button_of(&screen[start..], "Выкл");
    let (screen_id, _) = bot.active();
    bot.press_data_pending(&toggle, screen_id).await;

    let payload = latest_digest_payload(&bot).await;
    assert_eq!(payload["replaces"], json!([d1]), "{payload}");
    // До доставки выпущенной сводки удаления прежней нет.
    assert!(replace_delete_rows(&bot).await.is_empty());

    // Проходы воркера: сначала экран, затем выпущенная сводка; удаление
    // ставится только после доставки сводки.
    let mut worker = OutboxWorker::new(db.pool.clone(), bot.fake.clone()).only_chat(bot.chat);
    let mut clock = Instant::now();
    clock += StdDuration::from_secs(2);
    assert_eq!(
        worker.run_once(bot.now, clock).await.expect("screen pass"),
        1
    );
    assert!(replace_delete_rows(&bot).await.is_empty());
    clock += StdDuration::from_secs(2);
    assert_eq!(
        worker.run_once(bot.now, clock).await.expect("digest pass"),
        1
    );
    let (d2, html) = bot.latest();
    assert!(html.contains("Доброе утро"), "{html}");
    assert_ne!(d2, d1);
    let deletes = replace_delete_rows(&bot).await;
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert_eq!(deletes[0].0, "pending", "{deletes:?}");
    assert_eq!(
        deletes[0].1,
        format!("replace:{}:{d1}", bot.chat),
        "{deletes:?}"
    );
    assert_eq!(deletes[0].2["message_id"], json!(d1), "{deletes:?}");
    assert_eq!(deletes[0].2["cleanup"], json!(true), "{deletes:?}");
    assert!(
        !deleted(&bot, d1),
        "the delete must not run before its own pass"
    );

    // Следующий проход выполняет удаление: в чате одна сводка.
    clock += StdDuration::from_secs(2);
    worker.run_once(bot.now, clock).await.expect("delete pass");
    assert!(deleted(&bot, d1));
    let alive = alive_digests(&bot);
    assert_eq!(alive.len(), 1, "{alive:?}");
    assert_ne!(alive[0].0, d1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn digest_deferred_by_quiet_hours_replaces_the_previous_one_when_released_by_tick() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let yesterday = day - Duration::days(1);
    // Сводка в 07:00 попадает внутрь тихих часов 22:00–08:00.
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "digest_enabled": true,
            "digest_time": "07:00",
            "quiet_hours_enabled": true,
            "quiet_start": "22:00",
            "quiet_end": "08:00"
        }),
    )
    .await;

    // Вчерашняя сводка доставлена после конца тихих часов.
    let d1_at = local_utc(moscow, yesterday, 9, 0);
    bot.freeze_at(d1_at);
    let stats = scheduler(&db.pool)
        .tick(d1_at)
        .await
        .expect("yesterday tick");
    assert_eq!(stats.delivered, 1, "{stats:?}");
    bot.deliver().await;
    let (d1, html) = bot.latest();
    assert!(html.contains("Доброе утро"), "{html}");

    // 07:30: время сводки (07:00) прошло, но ещё тихо — запись планируется
    // и переносится тихими часами на их конец.
    let morning = local_utc(moscow, day, 7, 30);
    bot.advance(morning - bot.now);
    let stats = scheduler(&db.pool)
        .tick(morning)
        .await
        .expect("morning tick");
    assert_eq!(stats.delivered, 0, "{stats:?}");
    let (scheduled_at, deferred): (DateTime<Utc>, bool) = sqlx::query_as(
        "SELECT scheduled_at, deferred FROM notification_deliveries
         WHERE user_id = $1 AND kind = 'digest' AND status = 'pending'",
    )
    .bind(household.owner_id)
    .fetch_one(&db.pool)
    .await
    .expect("deferred digest");
    assert_eq!(scheduled_at, local_utc(moscow, day, 8, 0));
    assert!(deferred);

    // 08:00: тихие часы закончились, тик выпускает сводку, и она убирает прежнюю.
    let release_at = local_utc(moscow, day, 8, 0);
    let stats = scheduler(&db.pool)
        .tick(release_at)
        .await
        .expect("release tick");
    assert_eq!(stats.delivered, 1, "{stats:?}");
    let payload = latest_digest_payload(&bot).await;
    assert_eq!(payload["replaces"], json!([d1]), "{payload}");
    assert!(replace_delete_rows(&bot).await.is_empty());

    bot.advance(release_at - bot.now);
    // Первый проход воркера доставляет сводку и ставит удаление прежней.
    let mut worker = OutboxWorker::new(db.pool.clone(), bot.fake.clone()).only_chat(bot.chat);
    let mut clock = Instant::now();
    clock += StdDuration::from_secs(2);
    assert_eq!(
        worker.run_once(bot.now, clock).await.expect("digest pass"),
        1
    );
    let deletes = replace_delete_rows(&bot).await;
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert_eq!(deletes[0].0, "pending", "{deletes:?}");
    assert_eq!(
        deletes[0].1,
        format!("replace:{}:{d1}", bot.chat),
        "{deletes:?}"
    );
    assert_eq!(deletes[0].2["message_id"], json!(d1), "{deletes:?}");
    assert_eq!(deletes[0].2["cleanup"], json!(true), "{deletes:?}");
    assert!(
        !deleted(&bot, d1),
        "the delete must not run before its own pass"
    );

    // Следующий проход выполняет удаление: в чате одна сводка.
    clock += StdDuration::from_secs(2);
    worker.run_once(bot.now, clock).await.expect("delete pass");
    assert!(deleted(&bot, d1));
    let alive = alive_digests(&bot);
    assert_eq!(alive.len(), 1, "{alive:?}");
    assert_ne!(alive[0].0, d1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn urgent_bypass_delivers_urgent_reminder_snooze_and_single_assignment_during_quiet_hours() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = day();
    let night = local_utc(moscow, day, 23, 30);
    let due = local_utc(moscow, day, 23, 45);
    let morning = local_utc(moscow, day + Duration::days(1), 8, 0);

    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "digest_enabled": true,
            "digest_time": "23:30",
            "quiet_hours_enabled": true,
            "quiet_start": "22:00",
            "quiet_end": "08:00",
            "urgent_bypass_quiet_hours": true
        }),
    )
    .await;
    set_notifications(
        &db.pool,
        household.member_id,
        json!({"digest_enabled": false, "reminders_enabled": false, "quiet_hours_enabled": false}),
    )
    .await;

    let urgent_rem = create_task(&db.pool, &household, "Срочное напоминание", due, None).await;
    let urgent_snooze = create_task(&db.pool, &household, "Срочный snooze", due, None).await;
    let urgent_batched_snooze =
        create_task(&db.pool, &household, "Групповой срочный snooze", due, None).await;
    let urgent_assign = create_task(&db.pool, &household, "Срочное назначение", due, None).await;
    let urgent_batched_assign =
        create_task(&db.pool, &household, "Массовое назначение", due, None).await;
    let normal_rem = create_task(&db.pool, &household, "Обычное напоминание", due, None).await;

    for id in [
        urgent_rem.id,
        urgent_snooze.id,
        urgent_batched_snooze.id,
        urgent_assign.id,
        urgent_batched_assign.id,
    ] {
        sqlx::query("UPDATE items SET priority = 'urgent' WHERE id = $1")
            .bind(id)
            .execute(&db.pool)
            .await
            .expect("set urgent");
    }

    let urgent_snooze_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        urgent_snooze.id,
        "snooze",
        &notifications_repo::snooze_key(night),
        night,
        false,
    )
    .await;
    let urgent_batched_snooze_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        urgent_batched_snooze.id,
        "snooze",
        &notifications_repo::snooze_key(night),
        night,
        false,
    )
    .await;
    sqlx::query("UPDATE notification_deliveries SET batched = true WHERE id = $1")
        .bind(urgent_batched_snooze_id)
        .execute(&db.pool)
        .await
        .expect("mark batched snooze");
    let urgent_assign_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        urgent_assign.id,
        "assignment",
        "assignment:urgent-single",
        night,
        false,
    )
    .await;
    let urgent_batched_assign_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        urgent_batched_assign.id,
        "assignment",
        "assignment:urgent-batched",
        night,
        false,
    )
    .await;
    sqlx::query("UPDATE notification_deliveries SET batched = true WHERE id = $1")
        .bind(urgent_batched_assign_id)
        .execute(&db.pool)
        .await
        .expect("mark batched");
    let digest_id = insert_digest_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        &digest_occurrence_key(day),
        night,
        false,
    )
    .await;

    // Отключаем планирование автоматических напоминаний для задач, которые
    // проверяют snooze/assignment, оставив только reminder-задачи.
    for id in [
        urgent_snooze.id,
        urgent_batched_snooze.id,
        urgent_assign.id,
        urgent_batched_assign.id,
    ] {
        sqlx::query("UPDATE items SET reminder_mode = 'mute' WHERE id = $1")
            .bind(id)
            .execute(&db.pool)
            .await
            .expect("mute helper tasks");
    }
    // Вернём snooze-задачам default, чтобы snooze не отменился как Mute, и сдвинем
    // их due далеко вперёд, чтобы plan_reminders не создал лишнее reminder.
    let far_due = local_utc(moscow, day + Duration::days(3), 12, 0);
    for (item_id, delivery_id) in [
        (urgent_snooze.id, urgent_snooze_id),
        (urgent_batched_snooze.id, urgent_batched_snooze_id),
    ] {
        sqlx::query("UPDATE items SET reminder_mode = 'default', due_at = $2 WHERE id = $1")
            .bind(item_id)
            .bind(far_due)
            .execute(&db.pool)
            .await
            .expect("unmute snooze task");
        sqlx::query("UPDATE notification_deliveries SET origin_key = $2 WHERE id = $1")
            .bind(delivery_id)
            .bind(tasklerq::jobs::scheduler::snooze_origin(
                Some(far_due),
                None,
            ))
            .execute(&db.pool)
            .await
            .expect("update snooze origin");
    }

    let stats = scheduler(&db.pool).tick(night).await.expect("night tick");
    assert_eq!(stats.delivered, 4, "{stats:?}");

    let status_and_defer = |id: Uuid| {
        let pool = db.pool.clone();
        async move {
            sqlx::query_as::<_, (String, bool, DateTime<Utc>)>(
                "SELECT status::text, deferred, scheduled_at
                 FROM notification_deliveries WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("delivery row")
        }
    };

    // Срочные reminder, snooze (обычный и групповой) и одиночный assignment ушли немедленно.
    let urgent_rem_status: String = sqlx::query_scalar(
        "SELECT status::text FROM notification_deliveries
         WHERE item_id = $1 AND kind = 'reminder'",
    )
    .bind(urgent_rem.id)
    .fetch_one(&db.pool)
    .await
    .expect("urgent rem");
    assert_eq!(urgent_rem_status, "sent");
    assert_eq!(status_and_defer(urgent_snooze_id).await.0, "sent");
    assert_eq!(status_and_defer(urgent_batched_snooze_id).await.0, "sent");
    assert_eq!(status_and_defer(urgent_assign_id).await.0, "sent");

    // Массовое назначение (batched=true), обычное напоминание и сводка ждут конца тихих часов.
    let batched = status_and_defer(urgent_batched_assign_id).await;
    assert_eq!(batched, ("pending".into(), true, morning));

    let normal_rem_row: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at FROM notification_deliveries
         WHERE item_id = $1 AND kind = 'reminder'",
    )
    .bind(normal_rem.id)
    .fetch_one(&db.pool)
    .await
    .expect("normal rem");
    assert_eq!(normal_rem_row, ("pending".into(), true, morning));

    let digest_row = status_and_defer(digest_id).await;
    assert_eq!(digest_row, ("pending".into(), true, morning));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raising_priority_to_urgent_clears_deferred_and_delivers_immediately() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = day();
    let night = local_utc(moscow, day, 23, 30);
    let due_night = local_utc(moscow, day, 23, 45);
    let morning = local_utc(moscow, day + Duration::days(1), 8, 0);
    let due_morning = local_utc(moscow, day + Duration::days(1), 8, 15);

    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "digest_enabled": false,
            "quiet_hours_enabled": true,
            "quiet_start": "22:00",
            "quiet_end": "08:00",
            "urgent_bypass_quiet_hours": true
        }),
    )
    .await;
    set_notifications(
        &db.pool,
        household.member_id,
        json!({"digest_enabled": false, "reminders_enabled": false, "quiet_hours_enabled": false}),
    )
    .await;

    // 1) Обычная задача отложена тихими часами (scheduled_at = 08:00 != base 23:30).
    let night_item = create_task(&db.pool, &household, "Повышенная ночью", due_night, None).await;
    // 2) Отложенная задача, у которой scheduled_at == base (08:00) и deferred = true.
    let same_base_item = create_task(
        &db.pool,
        &household,
        "С тем же базовым временем",
        due_morning,
        None,
    )
    .await;
    deferred_reminder(
        &db.pool,
        &household,
        same_base_item.id,
        due_morning,
        morning,
    )
    .await;

    let sched = scheduler(&db.pool);
    assert_eq!(sched.tick(night).await.expect("first tick").delivered, 0);

    // Повышаем приоритет обеих задач до Urgent.
    for id in [night_item.id, same_base_item.id] {
        sqlx::query("UPDATE items SET priority = $2::item_priority WHERE id = $1")
            .bind(id)
            .bind(ItemPriority::Urgent)
            .execute(&db.pool)
            .await
            .expect("raise priority");
    }

    let stats = sched
        .tick(night + Duration::minutes(5))
        .await
        .expect("second tick");
    assert_eq!(stats.delivered, 1, "{stats:?}");

    let night_row: (String, bool) = sqlx::query_as(
        "SELECT status::text, deferred FROM notification_deliveries
         WHERE item_id = $1 AND kind = 'reminder'",
    )
    .bind(night_item.id)
    .fetch_one(&db.pool)
    .await
    .expect("night row");
    assert_eq!(night_row, ("sent".into(), false));

    // Даже при scheduled_at == base флаг deferred сброшен в false!
    let same_base_row: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at FROM notification_deliveries
         WHERE item_id = $1 AND kind = 'reminder'",
    )
    .bind(same_base_item.id)
    .fetch_one(&db.pool)
    .await
    .expect("same base row");
    assert_eq!(same_base_row, ("pending".into(), false, morning));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn urgent_bypass_release_handles_single_batch_future_snooze_and_preserves_normal_and_digest()
{
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = day();
    let at = local_utc(moscow, day, 6, 0);
    let future_snooze_at = local_utc(moscow, day, 7, 0);
    let release_at = local_utc(moscow, day, 8, 0);
    let due = local_utc(moscow, day, 9, 0);

    let before_settings = NotificationSettings {
        digest_enabled: true,
        quiet_hours_enabled: true,
        quiet_start: "22:00".into(),
        quiet_end: "08:00".into(),
        urgent_bypass_quiet_hours: false,
        ..NotificationSettings::default()
    };
    let after_settings = NotificationSettings {
        urgent_bypass_quiet_hours: true,
        ..before_settings.clone()
    };

    // Случай 1: 1 срочное напоминание + будущий срочный snooze + обычное напоминание +
    // будущий обычный snooze + сводка.
    set_notifications(
        &db.pool,
        household.owner_id,
        serde_json::to_value(&after_settings).expect("json"),
    )
    .await;

    let urgent_one = create_task(&db.pool, &household, "Срочная одна", due, None).await;
    let urgent_snooze_item = create_task(&db.pool, &household, "Срочный snooze", due, None).await;
    let urgent_batched_assign =
        create_task(&db.pool, &household, "Срочное массовое", due, None).await;
    let normal_item = create_task(&db.pool, &household, "Обычная", due, None).await;
    let normal_snooze_item = create_task(&db.pool, &household, "Обычный snooze", due, None).await;
    for id in [
        urgent_one.id,
        urgent_snooze_item.id,
        urgent_batched_assign.id,
    ] {
        sqlx::query("UPDATE items SET priority = 'urgent' WHERE id = $1")
            .bind(id)
            .execute(&db.pool)
            .await
            .expect("urgent");
    }

    deferred_reminder(&db.pool, &household, urgent_one.id, due, release_at).await;
    let urgent_snooze_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        urgent_snooze_item.id,
        "snooze",
        &notifications_repo::snooze_key(future_snooze_at),
        release_at,
        true,
    )
    .await;
    let urgent_batched_assign_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        urgent_batched_assign.id,
        "assignment",
        "assignment:urgent-batched-release",
        release_at,
        true,
    )
    .await;
    sqlx::query("UPDATE notification_deliveries SET batched = true WHERE id = $1")
        .bind(urgent_batched_assign_id)
        .execute(&db.pool)
        .await
        .expect("mark batched assignment");
    deferred_reminder(&db.pool, &household, normal_item.id, due, release_at).await;
    let normal_snooze_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        normal_snooze_item.id,
        "snooze",
        &notifications_repo::snooze_key(future_snooze_at),
        release_at,
        true,
    )
    .await;
    let digest_id = insert_digest_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        &digest_occurrence_key(day),
        release_at,
        true,
    )
    .await;

    let before = SettingsSnapshot::new(before_settings.clone(), moscow);
    let after = SettingsSnapshot::new(after_settings.clone(), moscow);
    let chat: i64 = sqlx::query_scalar("SELECT telegram_chat_id FROM users WHERE id = $1")
        .bind(household.owner_id)
        .fetch_one(&db.pool)
        .await
        .expect("chat");

    let mut tx = db.pool.begin().await.expect("tx");
    let prepared = prepare_settings_reconcile(&mut tx, household.owner_id, &before, &after, at)
        .await
        .expect("prepare");
    assert_eq!(prepared.kind(), ReconcileKind::UrgentBypass);
    assert_eq!(prepared.released_count(), 1);
    assert!(
        outbox_messages(&db.pool, chat).await.is_empty(),
        "prepare must not enqueue anything into outbox"
    );
    commit_settings_reconcile(&mut tx, prepared, at)
        .await
        .expect("commit");
    tx.commit().await.expect("tx commit");

    let sent = outbox_messages(&db.pool, chat).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("Срочная одна"), "{}", sent[0]);
    assert!(
        !sent[0].contains("Пока были тихие часы"),
        "single urgent release must be an ordinary message: {}",
        sent[0]
    );

    // Будущий срочный snooze восстановил свой срок и снял deferred = false.
    let urgent_snooze_row: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at
         FROM notification_deliveries WHERE id = $1",
    )
    .bind(urgent_snooze_id)
    .fetch_one(&db.pool)
    .await
    .expect("urgent snooze");
    assert_eq!(
        urgent_snooze_row,
        ("pending".into(), false, future_snooze_at)
    );

    // Обычный будущий snooze, обычное напоминание, массовое срочное назначение
    // и сводка остались нетронутыми в deferred на 08:00.
    let normal_item_row: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at
         FROM notification_deliveries WHERE item_id = $1 AND kind = 'reminder'",
    )
    .bind(normal_item.id)
    .fetch_one(&db.pool)
    .await
    .expect("normal item");
    assert_eq!(normal_item_row, ("pending".into(), true, release_at));

    let urgent_batched_assign_row: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at
         FROM notification_deliveries WHERE id = $1",
    )
    .bind(urgent_batched_assign_id)
    .fetch_one(&db.pool)
    .await
    .expect("urgent batched assignment");
    assert_eq!(
        urgent_batched_assign_row,
        ("pending".into(), true, release_at)
    );

    let normal_snooze_row: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at
         FROM notification_deliveries WHERE id = $1",
    )
    .bind(normal_snooze_id)
    .fetch_one(&db.pool)
    .await
    .expect("normal snooze");
    assert_eq!(normal_snooze_row, ("pending".into(), true, release_at));

    let digest_row: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at
         FROM notification_deliveries WHERE id = $1",
    )
    .bind(digest_id)
    .fetch_one(&db.pool)
    .await
    .expect("digest");
    assert_eq!(digest_row, ("pending".into(), true, release_at));

    // Случай 2: >= 2 срочных → сводное сообщение, сводка по-прежнему не выходит.
    let urgent_a = create_task(&db.pool, &household, "Срочная А", due, None).await;
    let urgent_b = create_task(&db.pool, &household, "Срочная Б", due, None).await;
    for id in [urgent_a.id, urgent_b.id] {
        sqlx::query("UPDATE items SET priority = 'urgent' WHERE id = $1")
            .bind(id)
            .execute(&db.pool)
            .await
            .expect("urgent");
        deferred_reminder(&db.pool, &household, id, due, release_at).await;
    }

    let mut tx = db.pool.begin().await.expect("tx2");
    let count = reconcile_settings_change(&mut tx, household.owner_id, &before, &after, at)
        .await
        .expect("reconcile");
    tx.commit().await.expect("tx2 commit");
    assert_eq!(count, 2);

    let sent_after = outbox_messages(&db.pool, chat).await;
    assert_eq!(sent_after.len(), 2, "{sent_after:?}");
    assert!(
        sent_after[1].contains("Пока были тихие часы"),
        "two urgent deliveries must form a batch: {}",
        sent_after[1]
    );
    assert_eq!(block_count(&sent_after[1], "⏰ напоминание"), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_settings_change_handles_noop_and_multi_field_transitions() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = day();
    let at = local_utc(moscow, day, 6, 0);
    let due = local_utc(moscow, day, 9, 0);
    let old_end = local_utc(moscow, day, 8, 0);
    let new_end = local_utc(moscow, day, 9, 0);

    let base_settings = NotificationSettings {
        digest_enabled: true,
        quiet_hours_enabled: true,
        quiet_start: "22:00".into(),
        quiet_end: "08:00".into(),
        urgent_bypass_quiet_hours: false,
        ..NotificationSettings::default()
    };
    let chat: i64 = sqlx::query_scalar("SELECT telegram_chat_id FROM users WHERE id = $1")
        .bind(household.owner_id)
        .fetch_one(&db.pool)
        .await
        .expect("chat");

    let urgent_item = create_task(&db.pool, &household, "Срочная мульти", due, None).await;
    sqlx::query("UPDATE items SET priority = 'urgent' WHERE id = $1")
        .bind(urgent_item.id)
        .execute(&db.pool)
        .await
        .expect("urgent");
    let normal_item = create_task(&db.pool, &household, "Обычная мульти", due, None).await;

    deferred_reminder(&db.pool, &household, urgent_item.id, due, old_end).await;
    deferred_reminder(&db.pool, &household, normal_item.id, due, old_end).await;
    let digest_id = insert_digest_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        &digest_occurrence_key(day),
        old_end,
        true,
    )
    .await;

    // 1) Правка без касания тихих часов/TZ/bypass → NoOp.
    let mut noop_settings = base_settings.clone();
    noop_settings.digest_skip_empty = true;
    set_notifications(
        &db.pool,
        household.owner_id,
        serde_json::to_value(&noop_settings).expect("json"),
    )
    .await;
    let mut tx = db.pool.begin().await.expect("tx noop");
    let prepared = prepare_settings_reconcile(
        &mut tx,
        household.owner_id,
        &SettingsSnapshot::new(base_settings.clone(), moscow),
        &SettingsSnapshot::new(noop_settings, moscow),
        at,
    )
    .await
    .expect("prepare noop");
    assert_eq!(prepared.kind(), ReconcileKind::None);
    assert_eq!(prepared.released_count(), 0);
    commit_settings_reconcile(&mut tx, prepared, at)
        .await
        .expect("commit noop");
    tx.commit().await.expect("tx noop commit");
    assert!(outbox_messages(&db.pool, chat).await.is_empty());
    let noop_rows: Vec<(String, bool, DateTime<Utc>)> = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at
         FROM notification_deliveries WHERE user_id = $1 ORDER BY id",
    )
    .bind(household.owner_id)
    .fetch_all(&db.pool)
    .await
    .expect("noop rows");
    assert_eq!(
        noop_rows,
        vec![
            ("pending".into(), true, old_end),
            ("pending".into(), true, old_end),
            ("pending".into(), true, old_end),
        ]
    );

    // 2) Мультипольная правка в тихих часах: urgent_bypass=true + quiet_end 08:00→09:00.
    // Срочная выходит сразу (UrgentBypass), а обычная и сводка переносятся на 09:00.
    let still_quiet_settings = NotificationSettings {
        quiet_end: "09:00".into(),
        urgent_bypass_quiet_hours: true,
        ..base_settings.clone()
    };
    set_notifications(
        &db.pool,
        household.owner_id,
        serde_json::to_value(&still_quiet_settings).expect("json"),
    )
    .await;
    let mut tx = db.pool.begin().await.expect("tx still quiet");
    let prepared = prepare_settings_reconcile(
        &mut tx,
        household.owner_id,
        &SettingsSnapshot::new(base_settings.clone(), moscow),
        &SettingsSnapshot::new(still_quiet_settings.clone(), moscow),
        at,
    )
    .await
    .expect("prepare still quiet");
    assert_eq!(prepared.kind(), ReconcileKind::UrgentBypass);
    assert_eq!(prepared.released_count(), 1);
    commit_settings_reconcile(&mut tx, prepared, at)
        .await
        .expect("commit still quiet");
    tx.commit().await.expect("tx still quiet commit");

    let msgs = outbox_messages(&db.pool, chat).await;
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert!(msgs[0].contains("Срочная мульти"), "{}", msgs[0]);

    let normal_row: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at
         FROM notification_deliveries WHERE item_id = $1 AND kind = 'reminder'",
    )
    .bind(normal_item.id)
    .fetch_one(&db.pool)
    .await
    .expect("normal retargeted");
    assert_eq!(normal_row, ("pending".into(), true, new_end));

    let digest_row: (String, bool, DateTime<Utc>) = sqlx::query_as(
        "SELECT status::text, deferred, scheduled_at
         FROM notification_deliveries WHERE id = $1",
    )
    .bind(digest_id)
    .fetch_one(&db.pool)
    .await
    .expect("digest retargeted");
    assert_eq!(digest_row, ("pending".into(), true, new_end));

    // 3) Мультипольная правка наружу из тихих часов: urgent_bypass=true + quiet_hours_enabled=false.
    // Должен случиться ровно один Manual-выпуск без дублей, включая сводку.
    let urgent_item2 = create_task(&db.pool, &household, "Срочная наружу", due, None).await;
    sqlx::query("UPDATE items SET priority = 'urgent' WHERE id = $1")
        .bind(urgent_item2.id)
        .execute(&db.pool)
        .await
        .expect("urgent2");
    deferred_reminder(&db.pool, &household, urgent_item2.id, due, new_end).await;

    let outside_settings = NotificationSettings {
        quiet_hours_enabled: false,
        urgent_bypass_quiet_hours: true,
        ..base_settings.clone()
    };
    set_notifications(
        &db.pool,
        household.owner_id,
        serde_json::to_value(&outside_settings).expect("json"),
    )
    .await;
    let mut tx = db.pool.begin().await.expect("tx outside");
    let prepared = prepare_settings_reconcile(
        &mut tx,
        household.owner_id,
        &SettingsSnapshot::new(base_settings, moscow),
        &SettingsSnapshot::new(outside_settings, moscow),
        at,
    )
    .await
    .expect("prepare outside");
    assert_eq!(prepared.kind(), ReconcileKind::Manual);
    assert_eq!(prepared.released_count(), 2);
    commit_settings_reconcile(&mut tx, prepared, at)
        .await
        .expect("commit outside");
    tx.commit().await.expect("tx outside commit");

    let msgs_after = outbox_messages(&db.pool, chat).await;
    // Было 1 сообщение + 1 сводное (2 задачи) + 1 сводка = 3 сообщения (никаких дублей).
    assert_eq!(msgs_after.len(), 3, "{msgs_after:?}");
    assert!(msgs_after[1].contains("Пока были тихие часы"));
    assert_eq!(block_count(&msgs_after[1], "⏰ напоминание"), 2);
    assert!(msgs_after[2].contains("Доброе утро"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raising_priority_to_urgent_delivers_all_day_d0_and_d1_deferred_across_midnight() {
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = day();
    let next_day = day + Duration::days(1);

    // Тихие часы 19:00–08:00: и #d0 (all_day_time = 23:00 в день D), и #d1
    // (all_day_eve_time = 20:00 в день D для срока D+1) попадают в тихие часы и
    // переносятся через полночь на D+1 08:00.
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "digest_enabled": false,
            "all_day_time": "23:00",
            "all_day_eve_enabled": true,
            "all_day_eve_time": "20:00",
            "quiet_hours_enabled": true,
            "quiet_start": "19:00",
            "quiet_end": "08:00",
            "urgent_bypass_quiet_hours": true
        }),
    )
    .await;
    set_notifications(
        &db.pool,
        household.member_id,
        json!({"digest_enabled": false, "reminders_enabled": false, "quiet_hours_enabled": false}),
    )
    .await;

    let mut d0_new = support::new_item(household.tasks_list_id, "Вседневная #d0 через полночь");
    d0_new.due_date = Some(day);
    d0_new.assignee_user_id = Some(household.owner_id);
    let d0_item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        d0_new,
    )
    .await;

    let mut d1_new = support::new_item(household.tasks_list_id, "Вседневная #d1 через полночь");
    d1_new.due_date = Some(next_day);
    d1_new.assignee_user_id = Some(household.owner_id);
    let d1_item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        d1_new,
    )
    .await;

    let sched = scheduler(&db.pool);
    // В день D в 23:05 обе обычные задачи откладываются тихими часами на D+1 08:00.
    assert_eq!(
        sched
            .tick(local_utc(moscow, day, 23, 5))
            .await
            .expect("night D tick")
            .delivered,
        0
    );

    let morning_next = local_utc(moscow, next_day, 8, 0);
    for (item_id, expected_suffix) in [(d0_item.id, "#d0"), (d1_item.id, "#d1")] {
        let row: (String, bool, DateTime<Utc>, String) = sqlx::query_as(
            "SELECT status::text, deferred, scheduled_at, occurrence_key
             FROM notification_deliveries
             WHERE item_id = $1 AND kind = 'reminder'",
        )
        .bind(item_id)
        .fetch_one(&db.pool)
        .await
        .expect("deferred all-day row");
        assert_eq!(row.0, "pending");
        assert!(row.1, "must be deferred: {row:?}");
        assert_eq!(row.2, morning_next);
        assert!(row.3.ends_with(expected_suffix), "{}", row.3);
    }

    // В D+1 02:00 (уже следующий локальный день, всё ещё тихо) повышаем приоритет до Urgent.
    for item_id in [d0_item.id, d1_item.id] {
        sqlx::query("UPDATE items SET priority = $2::item_priority WHERE id = $1")
            .bind(item_id)
            .bind(ItemPriority::Urgent)
            .execute(&db.pool)
            .await
            .expect("raise priority");
    }

    let stats = sched
        .tick(local_utc(moscow, next_day, 2, 0))
        .await
        .expect("after-midnight tick");
    assert_eq!(stats.delivered, 2, "{stats:?}");

    for item_id in [d0_item.id, d1_item.id] {
        let row: (String, bool) = sqlx::query_as(
            "SELECT status::text, deferred
             FROM notification_deliveries
             WHERE item_id = $1 AND kind = 'reminder'",
        )
        .bind(item_id)
        .fetch_one(&db.pool)
        .await
        .expect("delivered all-day row");
        assert_eq!(
            row,
            ("sent".into(), false),
            "item {item_id} must be delivered, not cancelled"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raising_priority_to_urgent_delivers_default_all_day_d0_and_d1_planned_during_quiet_hours()
{
    let db = support::isolated_db().await;
    let household = support::create_household(&db.pool).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = day();
    let next_day = day + Duration::days(1);

    // Дефолтные времена напоминаний (all_day_time = 09:00, all_day_eve_time = 20:00)
    // лежат ВНЕ тихих часов 22:00–08:00, но сами задачи создаются и планируются
    // в D 23:05 (внутри тихих часов) и переносятся через полночь на D+1 08:00.
    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "digest_enabled": false,
            "all_day_time": "09:00",
            "all_day_eve_enabled": true,
            "all_day_eve_time": "20:00",
            "quiet_hours_enabled": true,
            "quiet_start": "22:00",
            "quiet_end": "08:00",
            "urgent_bypass_quiet_hours": true
        }),
    )
    .await;
    set_notifications(
        &db.pool,
        household.member_id,
        json!({"digest_enabled": false, "reminders_enabled": false, "quiet_hours_enabled": false}),
    )
    .await;

    let mut d0_new = support::new_item(household.tasks_list_id, "Дефолтная #d0 ночью");
    d0_new.due_date = Some(day);
    d0_new.assignee_user_id = Some(household.owner_id);
    let d0_item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        d0_new,
    )
    .await;

    let mut d1_new = support::new_item(household.tasks_list_id, "Дефолтная #d1 ночью");
    d1_new.due_date = Some(next_day);
    d1_new.assignee_user_id = Some(household.owner_id);
    let d1_item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        d1_new,
    )
    .await;

    let sched = scheduler(&db.pool);
    assert_eq!(
        sched
            .tick(local_utc(moscow, day, 23, 5))
            .await
            .expect("night D tick")
            .delivered,
        0
    );

    let morning_next = local_utc(moscow, next_day, 8, 0);
    for (item_id, expected_suffix) in [(d0_item.id, "#d0"), (d1_item.id, "#d1")] {
        let row: (String, bool, DateTime<Utc>, String) = sqlx::query_as(
            "SELECT status::text, deferred, scheduled_at, occurrence_key
             FROM notification_deliveries
             WHERE item_id = $1 AND kind = 'reminder'",
        )
        .bind(item_id)
        .fetch_one(&db.pool)
        .await
        .expect("deferred default all-day row");
        assert_eq!(row.0, "pending");
        assert!(row.1, "must be deferred: {row:?}");
        assert_eq!(row.2, morning_next);
        assert!(row.3.ends_with(expected_suffix), "{}", row.3);
    }

    // Дополнительно проверяем сценарий с переносом границ до повышения приоритета:
    // задача с ранним created_at (D 10:00), отложенная ранее на D+1 08:00, после
    // сдвига quiet_start на 23:30 (так что ни scheduled_at, ни created_at не в тихих).
    let mut shifted_new = support::new_item(household.tasks_list_id, "Со сдвинутым quiet_start");
    shifted_new.due_date = Some(day);
    shifted_new.assignee_user_id = Some(household.owner_id);
    let shifted_item = support::create_item(
        &db.pool,
        &household,
        household.tasks_list_id,
        &household.owner(),
        shifted_new,
    )
    .await;
    let shifted_delivery_id = insert_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        shifted_item.id,
        "reminder",
        &tasklerq::jobs::scheduler::all_day_in_day_occurrence_key(day),
        morning_next,
        true,
    )
    .await;
    sqlx::query("UPDATE notification_deliveries SET created_at = $2 WHERE id = $1")
        .bind(shifted_delivery_id)
        .bind(local_utc(moscow, day, 10, 0))
        .execute(&db.pool)
        .await
        .expect("set daytime created_at");

    set_notifications(
        &db.pool,
        household.owner_id,
        json!({
            "digest_enabled": false,
            "all_day_time": "09:00",
            "all_day_eve_enabled": true,
            "all_day_eve_time": "20:00",
            "quiet_hours_enabled": true,
            "quiet_start": "23:30",
            "quiet_end": "08:00",
            "urgent_bypass_quiet_hours": true
        }),
    )
    .await;

    // В D+1 02:00 (следующий локальный день, всё ещё в ночных тихих часах)
    // повышаем приоритет всех трёх задач до Urgent.
    for item_id in [d0_item.id, d1_item.id, shifted_item.id] {
        sqlx::query("UPDATE items SET priority = $2::item_priority WHERE id = $1")
            .bind(item_id)
            .bind(ItemPriority::Urgent)
            .execute(&db.pool)
            .await
            .expect("raise priority");
    }

    let stats = sched
        .tick(local_utc(moscow, next_day, 2, 0))
        .await
        .expect("after-midnight tick");
    assert_eq!(stats.delivered, 3, "{stats:?}");

    for item_id in [d0_item.id, d1_item.id, shifted_item.id] {
        let row: (String, bool) = sqlx::query_as(
            "SELECT status::text, deferred
             FROM notification_deliveries
             WHERE item_id = $1 AND kind = 'reminder'",
        )
        .bind(item_id)
        .fetch_one(&db.pool)
        .await
        .expect("delivered all-day row");
        assert_eq!(
            row,
            ("sent".into(), false),
            "item {item_id} must be delivered, not cancelled"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enabling_urgent_bypass_in_quiet_settings_releases_only_urgent_with_banner() {
    let db = support::isolated_db().await;
    let mut bot = onboarded(&db.pool).await;
    let household = household_for(&db.pool, bot.chat).await;
    let moscow = chrono_tz::Europe::Moscow;
    let day = local_today(&bot, moscow);
    let at = local_utc(moscow, day, 6, 0);
    bot.advance(at - bot.now);
    quiet_settings(&db.pool, household.owner_id, true).await;

    let due = local_utc(moscow, day, 9, 0);
    let release_at = local_utc(moscow, day, 8, 0);
    let urgent = create_task(&db.pool, &household, "Срочный звонок", due, None).await;
    sqlx::query("UPDATE items SET priority = 'urgent'::item_priority WHERE id = $1")
        .bind(urgent.id)
        .execute(&db.pool)
        .await
        .expect("urgent priority");
    let normal = create_task(&db.pool, &household, "Обычная задача", due, None).await;
    deferred_reminder(&db.pool, &household, urgent.id, due, release_at).await;
    deferred_reminder(&db.pool, &household, normal.id, due, release_at).await;
    insert_digest_delivery(
        &db.pool,
        household.household_id,
        household.owner_id,
        &digest_occurrence_key(day),
        release_at,
        true,
    )
    .await;

    open_notifications(&mut bot).await;
    bot.press("Настроить тихие часы").await;
    bot.assert_screen_contains("Настройки › Уведомления › Тихие часы");
    bot.press("Срочные обходят тихие часы: Вкл").await;

    let screen = bot.screen();
    assert!(
        screen.contains("Срочные обходят тихие часы — накопилось 1 уведомление"),
        "{screen}"
    );
    let messages = bot.fake.messages(bot.chat);
    let banner_idx = messages
        .iter()
        .position(|(_, html)| {
            html.contains("Срочные обходят тихие часы — накопилось 1 уведомление")
        })
        .expect("banner message must be present");
    let urgent_idx = messages
        .iter()
        .position(|(_, html)| html.contains("Срочный звонок"))
        .expect("urgent notification must be released immediately");
    assert!(
        banner_idx < urgent_idx,
        "banner message ({banner_idx}) must appear strictly before released urgent notification ({urgent_idx}): {messages:?}"
    );
    assert!(
        !messages
            .iter()
            .any(|(_, html)| html.contains("Обычная задача") || html.contains("Доброе утро")),
        "normal reminder and digest must remain deferred: {messages:?}"
    );

    let pending_normal: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_deliveries
         WHERE item_id = $1 AND status = 'pending' AND deferred",
    )
    .bind(normal.id)
    .fetch_one(&db.pool)
    .await
    .expect("pending normal");
    assert_eq!(pending_normal, 1);

    let pending_digest: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notification_deliveries
         WHERE kind = 'digest' AND status = 'pending' AND deferred",
    )
    .fetch_one(&db.pool)
    .await
    .expect("pending digest");
    assert_eq!(pending_digest, 1);
}
