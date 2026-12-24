//! Интеграционные E2E-тесты Telegram UI для режима массового выбора (`Form::BulkSelect`)
//! и отмены массовых операций (`Action::BulkUndo`).

use crate::support;

use chrono::{Duration, Utc};
use sqlx::PgPool;
use support::telegram::{Harness, button_rows, buttons, present_with_banner};
use support::{TestHousehold, create_item, db, new_item, next_telegram_id, recurrence};
use tasklerq::domain::models::{ItemPatch, ItemStatus, ListKind, RecurrenceFreq};
use tasklerq::domain::recurrence::parse_timezone;
use tasklerq::domain::search::{FilterSpec, SavedViewScope};
use tasklerq::storage::repositories::{items, lists, saved_views};
use tasklerq::telegram::bot::model::{Action, Screen, Ui};
use tasklerq::telegram::rich::button;
use tasklerq::telegram::ru;
use uuid::Uuid;

async fn onboarded(pool: &PgPool, name: &str) -> Harness {
    let mut bot = Harness::new(pool, next_telegram_id()).named(name);
    bot.text("/start").await;
    bot.text("Семья").await;
    bot.press("Москва").await;
    bot.press("меню").await;
    bot
}

async fn household_for(pool: &PgPool, telegram_id: i64) -> TestHousehold {
    let (household_id, owner_id): (Uuid, Uuid) = sqlx::query_as(
        "SELECT household_id, id FROM users WHERE telegram_user_id = $1 AND deleted_at IS NULL",
    )
    .bind(telegram_id)
    .fetch_one(pool)
    .await
    .expect("user");
    let list = |kind: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>(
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

async fn user_id_for(pool: &PgPool, telegram_id: i64) -> Uuid {
    sqlx::query_scalar("SELECT id FROM users WHERE telegram_user_id = $1 AND deleted_at IS NULL")
        .bind(telegram_id)
        .fetch_one(pool)
        .await
        .expect("user id")
}

async fn invite(owner: &mut Harness, pool: &PgPool, name: &str) -> Harness {
    owner.press("Настройки").await;
    owner.press("Семья").await;
    owner.press("Пригласить").await;
    owner.press("Создать приглашение").await;
    let screen = owner.screen();
    let marker = "start=";
    let start = screen.find(marker).expect("invite link") + marker.len();
    let code: String = screen[start..]
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
        .collect();

    let mut member = Harness::sharing(pool, next_telegram_id(), owner.fake.clone()).named(name);
    member.text(&format!("/start {code}")).await;

    owner.press("К участникам").await;
    owner.press("Назад").await;
    owner.press("Назад").await;
    owner.deliver().await;
    member
}

fn assert_no_button(bot: &Harness, label: &str) {
    assert!(
        bot.find_button(label).is_none(),
        "button `{label}` must NOT be on screen:\n{}",
        bot.screen()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn select_button_visibility_and_placement_across_screens() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Петя").await;
    let hh = household_for(&db.pool, bot.chat).await;
    let now = bot.now;
    let moscow = parse_timezone("Europe/Moscow").expect("moscow tz");
    let today = now.with_timezone(&moscow).date_naive();
    let yesterday = today - Duration::days(1);

    // 1. BuiltInView: при пустой выдаче кнопки «☑️ Выбрать» нет.
    bot.press("📌 Виды").await;
    bot.press("⏰ Просроченные").await;
    assert_no_button(&bot, ru::BULK_SELECT_BUTTON);
    bot.press("⬅️ Назад").await;

    // 2. SavedView: при пустой выдаче кнопки «☑️ Выбрать» нет.
    let mut conn = db.pool.acquire().await.expect("conn");
    saved_views::create(
        &mut conn,
        hh.household_id,
        SavedViewScope::Household,
        None,
        "Срочный вид",
        FilterSpec {
            tags: vec!["дом".into()],
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("saved view");
    drop(conn);

    // Возвращаемся в «📌 Виды» через меню, чтобы увидеть новый вид.
    bot.press("⬅️ Назад").await;
    bot.press("📌 Виды").await;
    bot.press("Срочный вид").await;
    assert_no_button(&bot, ru::BULK_SELECT_BUTTON);
    bot.press("🏠 Меню").await;

    // 3. Results: при пустой выдаче кнопки «☑️ Выбрать» нет.
    bot.press("🔎 Поиск").await;
    bot.text("несуществующееслово123").await;
    assert_no_button(&bot, ru::BULK_SELECT_BUTTON);
    bot.press("⬅️ Назад").await;

    // 4. Mine: при пустой выдаче кнопки «☑️ Выбрать» нет.
    bot.press("👤 Мои задачи").await;
    assert_no_button(&bot, ru::BULK_SELECT_BUTTON);
    bot.press("⬅️ Назад").await;

    // 5. List(Tasks): если есть ТОЛЬКО выполненная сегодня задача и 0 открытых — «☑️ Выбрать» нет!
    let done_only = create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &hh.owner(),
        new_item(hh.tasks_list_id, "Уже сделанная сегодня"),
    )
    .await;
    let frozen_now = Utc::now() + Duration::seconds(1);
    bot.freeze_at(frozen_now);
    let mut conn = db.pool.acquire().await.expect("conn");
    items::complete(
        &mut conn,
        hh.household_id,
        &hh.owner(),
        done_only.id,
        None,
        "Europe/Moscow",
        frozen_now,
    )
    .await
    .expect("complete done_only");
    drop(conn);

    bot.press("📋 Задачи").await;
    bot.assert_screen_contains("Уже сделанная сегодня");
    assert_no_button(&bot, ru::BULK_SELECT_BUTTON);
    bot.press("⬅️ Назад").await;

    // Теперь создаём одну открытую просроченную задачу с тегом «дом», назначенную на владельца.
    let mut active_task = new_item(hh.tasks_list_id, "Починить кран");
    active_task.due_date = Some(yesterday);
    active_task.tags = vec!["дом".into()];
    active_task.assignee_user_id = Some(hh.owner_id);
    create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), active_task).await;

    // BuiltInView (непустой) -> есть «☑️ Выбрать».
    bot.press("📌 Виды").await;
    bot.press("⏰ Просроченные").await;
    bot.assert_has_button(ru::BULK_SELECT_BUTTON);
    bot.press("⬅️ Назад").await;

    // SavedView (непустой) -> «☑️ Выбрать» отдельным рядом ВЫШЕ «🎛 Изменить» и «🗑 Удалить».
    bot.press("Срочный вид").await;
    let rows = button_rows(&bot.screen());
    let select_row_idx = rows
        .iter()
        .position(|row| row.len() == 1 && row[0].0.contains(ru::BULK_SELECT_BUTTON))
        .unwrap_or_else(|| {
            panic!(
                "SavedView must have `[☑️ Выбрать]` in its own row:\n{}",
                bot.screen()
            )
        });
    let edit_delete_row_idx = rows
        .iter()
        .position(|row| {
            row.iter().any(|(l, _)| l.contains("🎛 Изменить"))
                && row.iter().any(|(l, _)| l.contains("🗑 Удалить"))
        })
        .unwrap_or_else(|| {
            panic!(
                "SavedView must have `[🎛 Изменить] [🗑 Удалить]` row:\n{}",
                bot.screen()
            )
        });
    assert!(
        select_row_idx < edit_delete_row_idx,
        "`[☑️ Выбрать]` row ({select_row_idx}) must be above `[🎛 Изменить] [🗑 Удалить]` ({edit_delete_row_idx}):\n{}",
        bot.screen()
    );
    bot.press("🏠 Меню").await;

    // Results (непустой) -> есть «☑️ Выбрать».
    bot.press("🔎 Поиск").await;
    bot.text("кран").await;
    bot.assert_has_button(ru::BULK_SELECT_BUTTON);
    bot.press("⬅️ Назад").await;

    // List(Tasks) (есть открытая задача) -> есть «☑️ Выбрать».
    bot.press("📋 Задачи").await;
    bot.assert_has_button(ru::BULK_SELECT_BUTTON);
    bot.press("⬅️ Назад").await;

    // Mine (есть открытая задача пользователя) -> есть «☑️ Выбрать».
    bot.press("👤 Мои задачи").await;
    bot.assert_has_button(ru::BULK_SELECT_BUTTON);
    bot.press("⬅️ Назад").await;

    // 6. Shopping и Checklist с открытыми позициями: «☑️ Выбрать» НЕТ, прежние ☐/☑ и 🧹 Очистить сохранены.
    create_item(
        &db.pool,
        &hh,
        hh.shopping_list_id,
        &hh.owner(),
        new_item(hh.shopping_list_id, "Молоко"),
    )
    .await;

    let mut conn = db.pool.acquire().await.expect("conn");
    let checklist = lists::create(
        &mut conn,
        hh.household_id,
        ListKind::Checklist,
        "В поездку",
        now,
    )
    .await
    .expect("checklist");
    drop(conn);
    create_item(
        &db.pool,
        &hh,
        checklist.id,
        &hh.owner(),
        new_item(checklist.id, "Паспорт"),
    )
    .await;

    // Shopping: нет «☑️ Выбрать», есть «☐ Молоко», после нажатия — «☑ Молоко» и «🧹 Очистить».
    bot.press("🛒 Покупки").await;
    assert_no_button(&bot, ru::BULK_SELECT_BUTTON);
    bot.assert_has_button("☐ Молоко");
    bot.press("☐ Молоко").await;
    bot.assert_has_button("☑ Молоко");
    bot.assert_has_button("🧹 Очистить");
    assert_no_button(&bot, ru::BULK_SELECT_BUTTON);
    bot.press("⬅️ Назад").await;

    // Checklist: через «🗂 Все списки» -> «В поездку»: нет «☑️ Выбрать», есть ☐/☑ и «🧹 Очистить».
    bot.text("/menu").await;
    bot.press("🗂 Все списки").await;
    bot.press("В поездку").await;
    assert_no_button(&bot, ru::BULK_SELECT_BUTTON);
    bot.assert_has_button("☐ Паспорт");
    bot.press("☐ Паспорт").await;
    bot.assert_has_button("☑ Паспорт");
    bot.assert_has_button("🧹 Очистить");
    assert_no_button(&bot, ru::BULK_SELECT_BUTTON);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overdue_bulk_reschedule_tomorrow_and_undo_window_and_forbidden() {
    let db = db().await;
    let mut owner = onboarded(&db.pool, "Петя").await;
    let hh = household_for(&db.pool, owner.chat).await;
    let mut member = invite(&mut owner, &db.pool, "Маша").await;

    let moscow = parse_timezone("Europe/Moscow").expect("moscow tz");
    let now_for_seed = Utc::now();
    let seed_today = now_for_seed.with_timezone(&moscow).date_naive();
    let yesterday = seed_today - Duration::days(1);

    let mut date_task = new_item(hh.tasks_list_id, "Просроченный отчёт");
    date_task.due_date = Some(yesterday);
    let date_task = create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), date_task).await;

    let original_due_at = now_for_seed - Duration::hours(24);
    let mut time_task = new_item(hh.tasks_list_id, "Просроченный звонок");
    time_task.due_at = Some(original_due_at);
    let time_task = create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), time_task).await;
    let expected_local_time = time_task
        .due_at
        .expect("persisted due_at")
        .with_timezone(&moscow)
        .time();

    // Замораживаем часы строго ПОСЛЕ создания задач, чтобы события bulk_apply были новее create_item,
    // и вычисляем ожидаемое «Завтра» от замороженного `base_now` (без риска полуночного флака по MSK).
    let base_now = Utc::now() + Duration::seconds(1);
    let tomorrow = base_now.with_timezone(&moscow).date_naive() + Duration::days(1);
    owner.freeze_at(base_now);
    member.freeze_at(base_now);

    // 1. ⏰ Просроченные -> ☑️ Выбрать -> ☑️ Все (2) -> 📅 Срок -> Завтра.
    owner.press("📌 Виды").await;
    owner.press("⏰ Просроченные").await;
    owner.press(ru::BULK_SELECT_BUTTON).await;
    owner.press("☑️ Все (2)").await;
    owner.press(ru::BULK_DUE_BUTTON).await;
    owner.press(ru::BULK_DUE_TOMORROW_BUTTON).await;

    let after_apply = owner.screen();
    assert!(
        after_apply.contains("Просроченные"),
        "must return to Overdue screen:\n{after_apply}"
    );
    assert!(
        after_apply.contains("Перенесено: 2"),
        "banner must show applied count:\n{after_apply}"
    );
    owner.assert_has_button(ru::BULK_UNDO_BUTTON);

    // Проверяем реальное изменение due_date / due_at в БД.
    let mut conn = db.pool.acquire().await.expect("conn");
    let updated_date = items::get(&mut conn, hh.household_id, date_task.id)
        .await
        .expect("date_task");
    let updated_time = items::get(&mut conn, hh.household_id, time_task.id)
        .await
        .expect("time_task");
    assert_eq!(updated_date.due_date, Some(tomorrow));
    let updated_time_local = updated_time.due_at.expect("due_at").with_timezone(&moscow);
    assert_eq!(updated_time_local.date_naive(), tomorrow);
    assert_eq!(updated_time_local.time(), expected_local_time);
    let bulk_op_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM bulk_operations WHERE household_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(hh.household_id)
    .fetch_one(&mut *conn)
    .await
    .expect("bulk_operation_id");
    drop(conn);

    // 2. Попытка отмены чужим участником (member) -> баннер про 403, задачи в БД не откатываются.
    present_with_banner(
        &db.pool,
        member.chat,
        member.now,
        &Screen::Menu,
        Ui::new().heading("Тест"),
        "Чужая операция",
        vec![button(
            ru::BULK_UNDO_BUTTON,
            Action::BulkUndo {
                bulk_operation_id: bulk_op_id,
                back: Screen::Menu,
            },
        )],
    )
    .await;
    member.deliver().await;
    member.press(ru::BULK_UNDO_BUTTON).await;
    member.assert_screen_contains("Отменить может только автор операции или владелец");

    let mut conn = db.pool.acquire().await.expect("conn");
    let still_tomorrow = items::get(&mut conn, hh.household_id, date_task.id)
        .await
        .expect("date_task after forbidden undo");
    assert_eq!(still_tomorrow.due_date, Some(tomorrow));
    let still_tomorrow_time = items::get(&mut conn, hh.household_id, time_task.id)
        .await
        .expect("time_task after forbidden undo")
        .due_at
        .expect("due_at")
        .with_timezone(&moscow);
    assert_eq!(still_tomorrow_time.date_naive(), tomorrow);
    assert_eq!(still_tomorrow_time.time(), expected_local_time);
    drop(conn);

    // 3. Автор нажимает «↩️ Отменить» в пределах 10 минут -> задачи откатываются к прежним срокам.
    owner.advance(Duration::minutes(5));
    owner.press(ru::BULK_UNDO_BUTTON).await;
    owner.assert_screen_contains("Отменено: 2");

    let mut conn = db.pool.acquire().await.expect("conn");
    let reverted_date = items::get(&mut conn, hh.household_id, date_task.id)
        .await
        .expect("reverted date_task");
    let reverted_time = items::get(&mut conn, hh.household_id, time_task.id)
        .await
        .expect("reverted time_task");
    assert_eq!(reverted_date.due_date, Some(yesterday));
    assert_eq!(reverted_time.due_at, time_task.due_at);
    drop(conn);

    // 4. Повторяем перенос и сдвигаем время > 10 минут -> «Время отмены истекло», задачи не откатываются.
    owner.press(ru::BULK_SELECT_BUTTON).await;
    owner.press("☑️ Все (2)").await;
    owner.press(ru::BULK_DUE_BUTTON).await;
    owner.press(ru::BULK_DUE_TOMORROW_BUTTON).await;
    owner.assert_screen_contains("Перенесено: 2");

    owner.advance(Duration::minutes(11));
    owner.press(ru::BULK_UNDO_BUTTON).await;
    owner.assert_screen_contains("Время отмены истекло");

    let mut conn = db.pool.acquire().await.expect("conn");
    let after_expired_date = items::get(&mut conn, hh.household_id, date_task.id)
        .await
        .expect("date_task after expired undo");
    let after_expired_time = items::get(&mut conn, hh.household_id, time_task.id)
        .await
        .expect("time_task after expired undo");
    assert_eq!(after_expired_date.due_date, Some(tomorrow));
    let after_expired_time_local = after_expired_time
        .due_at
        .expect("due_at")
        .with_timezone(&moscow);
    assert_eq!(after_expired_time_local.date_naive(), tomorrow);
    assert_eq!(after_expired_time_local.time(), expected_local_time);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selection_pagination_toggle_page_clear_and_hidden_action_buttons() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Петя").await;
    let hh = household_for(&db.pool, bot.chat).await;

    for idx in 1..=10 {
        create_item(
            &db.pool,
            &hh,
            hh.tasks_list_id,
            &hh.owner(),
            new_item(hh.tasks_list_id, &format!("Задача {idx:02}")),
        )
        .await;
    }

    bot.press("📋 Задачи").await;
    bot.press(ru::BULK_SELECT_BUTTON).await;

    // 1. При 0 выбранных кнопки действий скрыты, видны кнопки выбора и «✖ Отмена».
    bot.assert_screen_contains("Выбор · Выбрано: 0 из 10");
    bot.assert_has_button(ru::BULK_SELECT_PAGE_BUTTON);
    bot.assert_has_button("☑️ Все (10)");
    bot.assert_has_button(ru::BULK_CLEAR_BUTTON);
    bot.assert_has_button("✖ Отмена");
    for action_btn in [
        ru::BULK_DUE_BUTTON,
        ru::BULK_MOVE_LIST_BUTTON,
        ru::BULK_ASSIGN_BUTTON,
        "✓ Выполнено",
        ru::BULK_DELETE_BUTTON,
    ] {
        assert_no_button(&bot, action_btn);
    }

    // 2. После выбора 1 элемента кнопки действий появляются; после «✖ Сброс» снова исчезают.
    let first_item = buttons(&bot.screen())
        .into_iter()
        .find(|(label, _)| label.starts_with("☐ "))
        .expect("first toggle button")
        .0;
    bot.press(&first_item).await;
    bot.assert_screen_contains("Выбор · Выбрано: 1 из 10");
    for action_btn in [
        ru::BULK_DUE_BUTTON,
        ru::BULK_MOVE_LIST_BUTTON,
        ru::BULK_ASSIGN_BUTTON,
        "✓ Выполнено",
        ru::BULK_DELETE_BUTTON,
    ] {
        bot.assert_has_button(action_btn);
    }

    bot.press(ru::BULK_CLEAR_BUTTON).await;
    bot.assert_screen_contains("Выбор · Выбрано: 0 из 10");
    for action_btn in [
        ru::BULK_DUE_BUTTON,
        ru::BULK_MOVE_LIST_BUTTON,
        ru::BULK_ASSIGN_BUTTON,
        "✓ Выполнено",
        ru::BULK_DELETE_BUTTON,
    ] {
        assert_no_button(&bot, action_btn);
    }

    // 3. Union/toggle на «☑️ Страницу»: выбор 1 элемента -> «☑️ Страницу» добавляет остальные 7 (=8);
    // повторное нажатие «☑️ Страницу» снимает выделение со всей стр. 1 (=0).
    let first_item = buttons(&bot.screen())
        .into_iter()
        .find(|(label, _)| label.starts_with("☐ "))
        .expect("first toggle button")
        .0;
    bot.press(&first_item).await;
    bot.assert_screen_contains("Выбор · Выбрано: 1 из 10");

    bot.press(ru::BULK_SELECT_PAGE_BUTTON).await;
    bot.assert_screen_contains("Выбор · Выбрано: 8 из 10");

    bot.press(ru::BULK_SELECT_PAGE_BUTTON).await;
    bot.assert_screen_contains("Выбор · Выбрано: 0 из 10");

    // 4. Пагинация: выбор 1 элемента на стр. 1, переход на стр. 2 и выбор там сохраняет выбор со стр. 1.
    let page1_item = buttons(&bot.screen())
        .into_iter()
        .find(|(label, _)| label.starts_with("☐ "))
        .expect("page 1 item")
        .0;
    bot.press(&page1_item).await;
    bot.assert_screen_contains("Выбор · Выбрано: 1 из 10");

    bot.press("→").await;
    bot.assert_screen_contains("Страница 2 из 2");
    bot.assert_screen_contains("Выбор · Выбрано: 1 из 10");

    let page2_item = buttons(&bot.screen())
        .into_iter()
        .find(|(label, _)| label.starts_with("☐ "))
        .expect("page 2 item")
        .0;
    bot.press(&page2_item).await;
    bot.assert_screen_contains("Выбор · Выбрано: 2 из 10");

    bot.press("←").await;
    bot.assert_screen_contains("Страница 1 из 2");
    bot.assert_screen_contains("Выбор · Выбрано: 2 из 10");
    let checked_on_page1 = buttons(&bot.screen())
        .into_iter()
        .filter(|(label, _)| label.starts_with("☑ "))
        .count();
    assert_eq!(checked_on_page1, 1, "page 1 selection must be preserved");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_move_list_assign_and_complete_flows() {
    let db = db().await;
    let mut owner = onboarded(&db.pool, "Петя").await;
    let hh = household_for(&db.pool, owner.chat).await;
    let member = invite(&mut owner, &db.pool, "Маша").await;
    let member_id = user_id_for(&db.pool, member.chat).await;
    let now = owner.now;

    let t1 = create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &hh.owner(),
        new_item(hh.tasks_list_id, "Купить краску"),
    )
    .await;
    let t2 = create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &hh.owner(),
        new_item(hh.tasks_list_id, "Покрасить забор"),
    )
    .await;

    // 1. «📋 В список» при отсутствии другого списка того же вида -> баннер на Selecting.
    owner.press("📋 Задачи").await;
    owner.press(ru::BULK_SELECT_BUTTON).await;
    owner.press("☑️ Все (2)").await;
    owner.press(ru::BULK_MOVE_LIST_BUTTON).await;
    owner.assert_screen_contains("Нет другого списка того же вида");
    owner.assert_screen_contains("Выбор · Выбрано: 2 из 2");

    // 2. Создаём второй список задач «Дача» -> «📋 В список» переносит задачи.
    let mut conn = db.pool.acquire().await.expect("conn");
    let dacha = lists::create(&mut conn, hh.household_id, ListKind::Tasks, "Дача", now)
        .await
        .expect("dacha list");
    drop(conn);

    owner.press(ru::BULK_MOVE_LIST_BUTTON).await;
    owner.assert_has_button("📋 Дача");
    owner.assert_has_button(ru::BACK_BUTTON);
    owner.press("📋 Дача").await;
    owner.assert_screen_contains("Перемещено: 2");
    owner.assert_has_button(ru::BULK_UNDO_BUTTON);

    let mut conn = db.pool.acquire().await.expect("conn");
    assert_eq!(
        items::get(&mut conn, hh.household_id, t1.id)
            .await
            .expect("t1")
            .list_id,
        dacha.id
    );
    assert_eq!(
        items::get(&mut conn, hh.household_id, t2.id)
            .await
            .expect("t2")
            .list_id,
        dacha.id
    );
    drop(conn);

    // 3. «👤 Назначить»: назначить участнику Маше, затем снять через «👥 Общая».
    owner.press("⬅️ Назад").await;
    owner.press("🗂 Все списки").await;
    owner.press("Дача").await;
    owner.press(ru::BULK_SELECT_BUTTON).await;
    owner.press("☑️ Все (2)").await;
    owner.press(ru::BULK_ASSIGN_BUTTON).await;
    owner.assert_has_button("👥 Общая");
    owner.assert_has_button("Маша");
    owner.assert_has_button(ru::BACK_BUTTON);
    owner.press("Маша").await;
    owner.assert_screen_contains("Назначено: 2");
    owner.assert_has_button(ru::BULK_UNDO_BUTTON);

    let mut conn = db.pool.acquire().await.expect("conn");
    assert_eq!(
        items::get(&mut conn, hh.household_id, t1.id)
            .await
            .expect("t1")
            .assignee_user_id,
        Some(member_id)
    );
    assert_eq!(
        items::get(&mut conn, hh.household_id, t2.id)
            .await
            .expect("t2")
            .assignee_user_id,
        Some(member_id)
    );
    drop(conn);

    owner.press(ru::BULK_SELECT_BUTTON).await;
    owner.press("☑️ Все (2)").await;
    owner.press(ru::BULK_ASSIGN_BUTTON).await;
    owner.press("👥 Общая").await;
    owner.assert_screen_contains("Снято назначение: 2");

    let mut conn = db.pool.acquire().await.expect("conn");
    assert_eq!(
        items::get(&mut conn, hh.household_id, t1.id)
            .await
            .expect("t1")
            .assignee_user_id,
        None
    );
    assert_eq!(
        items::get(&mut conn, hh.household_id, t2.id)
            .await
            .expect("t2")
            .assignee_user_id,
        None
    );
    drop(conn);

    // 4. «✓ Выполнено» -> задачи переходят в Done.
    owner.press(ru::BULK_SELECT_BUTTON).await;
    owner.press("☑️ Все (2)").await;
    owner.press("✓ Выполнено").await;
    owner.assert_screen_contains("Выполнено: 2");
    owner.assert_has_button(ru::BULK_UNDO_BUTTON);

    let mut conn = db.pool.acquire().await.expect("conn");
    assert_eq!(
        items::get(&mut conn, hh.household_id, t1.id)
            .await
            .expect("t1")
            .status,
        ItemStatus::Done
    );
    assert_eq!(
        items::get(&mut conn, hh.household_id, t2.id)
            .await
            .expect("t2")
            .status,
        ItemStatus::Done
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_delete_confirmation_recurring_warning_back_and_confirm() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Петя").await;
    let hh = household_for(&db.pool, bot.chat).await;
    let moscow = parse_timezone("Europe/Moscow").expect("moscow tz");
    let today = bot.now.with_timezone(&moscow).date_naive();

    let regular = create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &hh.owner(),
        new_item(hh.tasks_list_id, "Разовая задача"),
    )
    .await;

    let mut recurring_item = new_item(hh.tasks_list_id, "Повторяющаяся задача");
    recurring_item.due_date = Some(today);
    recurring_item.recurrence = Some(recurrence(RecurrenceFreq::Weekly, vec![1]));
    let recurring_item =
        create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), recurring_item).await;

    bot.press("📋 Задачи").await;
    bot.press(ru::BULK_SELECT_BUTTON).await;
    bot.press("☑️ Все (2)").await;
    bot.press(ru::BULK_DELETE_BUTTON).await;

    // 1. Экран подтверждения содержит число выбранных, предупреждение о серии и «⬅️ Назад».
    let confirm = bot.screen();
    assert!(confirm.contains("Удалить выбранные?"), "{confirm}");
    assert!(confirm.contains("Выбрано элементов: 2."), "{confirm}");
    assert!(
        confirm.contains("будет удалена вся серия"),
        "must warn about deleting entire recurring series:\n{confirm}"
    );
    bot.assert_has_button("🗑 Да, удалить");
    bot.assert_has_button(ru::BACK_BUTTON);

    // 2. «⬅️ Назад» возвращает на Selecting с сохранением выбора, задачи в БД НЕ удалены.
    bot.press(ru::BACK_BUTTON).await;
    bot.assert_screen_contains("Выбор · Выбрано: 2 из 2");

    let mut conn = db.pool.acquire().await.expect("conn");
    assert!(
        items::get(&mut conn, hh.household_id, regular.id)
            .await
            .is_ok(),
        "regular task must NOT be deleted after Back"
    );
    assert!(
        items::get(&mut conn, hh.household_id, recurring_item.id)
            .await
            .is_ok(),
        "recurring task must NOT be deleted after Back"
    );
    drop(conn);

    // 3. Подтверждение «🗑 Да, удалить» мягко удаляет задачи и показывает баннер с «↩️ Отменить».
    bot.press(ru::BULK_DELETE_BUTTON).await;
    bot.press("🗑 Да, удалить").await;
    bot.assert_screen_contains("Удалено: 2");
    bot.assert_has_button(ru::BULK_UNDO_BUTTON);

    let deleted_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items WHERE id = ANY($1) AND deleted_at IS NOT NULL",
    )
    .bind(vec![regular.id, recurring_item.id])
    .fetch_one(&db.pool)
    .await
    .expect("deleted_count");
    assert_eq!(deleted_count, 2, "both tasks must be soft-deleted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_limit_100_on_select_all_manual_toggle_and_select_page() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Петя").await;
    let hh = household_for(&db.pool, bot.chat).await;
    let now = bot.now;

    // Вставляем 101 открытую задачу.
    for idx in 1..=101 {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO items (
                 id, household_id, list_id, title, status, priority, source,
                 created_by_user_id, created_at, updated_at
             )
             VALUES ($1, $2, $3, $4, 'open', 'normal', 'telegram', $5, $6, $6)",
        )
        .bind(id)
        .bind(hh.household_id)
        .bind(hh.tasks_list_id)
        .bind(format!("Задача {idx:03}"))
        .bind(hh.owner_id)
        .bind(now)
        .execute(&db.pool)
        .await
        .expect("insert item");
    }

    bot.press("📋 Задачи").await;
    bot.press(ru::BULK_SELECT_BUTTON).await;
    bot.assert_screen_contains("Выбор · Выбрано: 0 из 101");
    bot.assert_has_button("☑️ Все (101)");

    // 1. «☑️ Все (101)» показывает баннер про лимит 100 без обрезания и без изменения selected.
    bot.press("☑️ Все (101)").await;
    bot.assert_screen_contains("Найдено больше 100 элементов");
    bot.assert_screen_contains("Выбор · Выбрано: 0 из 101");

    // 2. Выбираем первые 12 страниц (12 * 8 = 96 элементов) и переходим на 13-ю (5 элементов).
    for _ in 0..12 {
        bot.press(ru::BULK_SELECT_PAGE_BUTTON).await;
        bot.press("→").await;
    }
    bot.assert_screen_contains("Выбор · Выбрано: 96 из 101");

    // «☑️ Страницу» на 13-й странице дало бы 96 + 5 = 101 > 100 -> баннер лимита, без частичного обрезания!
    bot.press(ru::BULK_SELECT_PAGE_BUTTON).await;
    bot.assert_screen_contains("Можно выбрать не более 100 элементов");
    bot.assert_screen_contains("Выбор · Выбрано: 96 из 101");

    // 3. Вручную добираем 4 элемента до ровно 100.
    for expected in 97..=100 {
        let unchecked = buttons(&bot.screen())
            .into_iter()
            .find(|(label, _)| label.starts_with("☐ "))
            .expect("unchecked item on last page")
            .0;
        bot.press(&unchecked).await;
        bot.assert_screen_contains(&format!("Выбор · Выбрано: {expected} из 101"));
    }

    // Попытка вручную выбрать 101-й элемент -> баннер «Можно выбрать не более 100 элементов», selected = 100.
    let item_101 = buttons(&bot.screen())
        .into_iter()
        .find(|(label, _)| label.starts_with("☐ "))
        .expect("101st unchecked item")
        .0;
    bot.press(&item_101).await;
    bot.assert_screen_contains("Можно выбрать не более 100 элементов");
    bot.assert_screen_contains("Выбор · Выбрано: 100 из 101");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_deleted_during_selection_before_apply_and_before_undo_preserves_db_writes() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Петя").await;
    let hh = household_for(&db.pool, bot.chat).await;
    let moscow = parse_timezone("Europe/Moscow").expect("moscow tz");

    // 1. Удаление SavedView во время выбора -> форма закрывается и возвращает на Views с баннером.
    let seed_yesterday = Utc::now().with_timezone(&moscow).date_naive() - Duration::days(1);
    let mut task_a = new_item(hh.tasks_list_id, "Задача для вида");
    task_a.due_date = Some(seed_yesterday);
    task_a.tags = vec!["вид".into()];
    let task_a = create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), task_a).await;

    // Замораживаем часы после create_item, чтобы дата «Завтра»/«Сегодня» не зависела от полуночи MSK.
    let now = Utc::now() + Duration::seconds(1);
    bot.freeze_at(now);
    let today = now.with_timezone(&moscow).date_naive();
    let tomorrow = today + Duration::days(1);

    let mut conn = db.pool.acquire().await.expect("conn");
    let view_during = saved_views::create(
        &mut conn,
        hh.household_id,
        SavedViewScope::Household,
        None,
        "Удаляемый вид",
        FilterSpec {
            tags: vec!["вид".into()],
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("view_during");
    drop(conn);

    bot.press("📌 Виды").await;
    bot.press("Удаляемый вид").await;
    bot.press(ru::BULK_SELECT_BUTTON).await;

    let mut conn = db.pool.acquire().await.expect("conn");
    saved_views::delete(
        &mut conn,
        hh.household_id,
        view_during.id,
        Some(hh.owner_id),
    )
    .await
    .expect("delete view_during");
    drop(conn);

    bot.press("☑️ Все (1)").await;
    bot.assert_screen_contains("Вид был удалён или больше недоступен");
    bot.assert_has_button("➕ Новый вид");

    // 2. Архивация TaskList во время выбора -> форма закрывается и возвращает на Menu с баннером.
    let mut conn = db.pool.acquire().await.expect("conn");
    let temp_list = lists::create(
        &mut conn,
        hh.household_id,
        ListKind::Tasks,
        "Временный список",
        now,
    )
    .await
    .expect("temp_list");
    drop(conn);

    create_item(
        &db.pool,
        &hh,
        temp_list.id,
        &hh.owner(),
        new_item(temp_list.id, "Временная задача"),
    )
    .await;

    bot.press("⬅️ Назад").await;
    bot.text("/menu").await;
    bot.press("🗂 Все списки").await;
    bot.press("Временный список").await;
    bot.press(ru::BULK_SELECT_BUTTON).await;

    let mut conn = db.pool.acquire().await.expect("conn");
    lists::update(
        &mut conn,
        hh.household_id,
        temp_list.id,
        None,
        Some(true),
        true,
        now,
    )
    .await
    .expect("archive temp_list");
    drop(conn);

    bot.press("☑️ Все (1)").await;
    bot.assert_screen_contains("Список был удалён или отправлен в архив");
    bot.assert_has_button("📌 Виды");

    // 3. SavedView удалён ПОСЛЕ входа в выбор, но ПЕРЕД нажатием действия («Завтра»):
    // изменение в БД сохраняется (SAVEPOINT не откатывается), пользователь попадает в Menu с баннером итога.
    let mut conn = db.pool.acquire().await.expect("conn");
    let view_before_apply = saved_views::create(
        &mut conn,
        hh.household_id,
        SavedViewScope::Household,
        None,
        "Вид до применения",
        FilterSpec {
            tags: vec!["вид".into()],
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("view_before_apply");
    drop(conn);

    bot.press("📌 Виды").await;
    bot.press("Вид до применения").await;
    bot.press(ru::BULK_SELECT_BUTTON).await;
    bot.press("☑️ Все (1)").await;
    bot.press(ru::BULK_DUE_BUTTON).await;

    let mut conn = db.pool.acquire().await.expect("conn");
    saved_views::delete(
        &mut conn,
        hh.household_id,
        view_before_apply.id,
        Some(hh.owner_id),
    )
    .await
    .expect("delete view_before_apply");
    drop(conn);

    bot.press(ru::BULK_DUE_TOMORROW_BUTTON).await;
    bot.assert_screen_contains("Перенесено: 1");
    bot.assert_has_button("📌 Виды");
    bot.assert_has_button(ru::BULK_UNDO_BUTTON);

    let mut conn = db.pool.acquire().await.expect("conn");
    let persisted = items::get(&mut conn, hh.household_id, task_a.id)
        .await
        .expect("task_a persisted");
    assert_eq!(
        persisted.due_date,
        Some(tomorrow),
        "DB update must NOT be rolled back when back SavedView is deleted"
    );
    drop(conn);

    // 4. SavedView удалён ПЕРЕД нажатием «↩️ Отменить»:
    // откат в БД сохраняется (SAVEPOINT не откатывается), пользователь попадает в Menu с баннером «Отменено: 1».
    let mut conn = db.pool.acquire().await.expect("conn");
    let view_before_undo = saved_views::create(
        &mut conn,
        hh.household_id,
        SavedViewScope::Household,
        None,
        "Вид до отмены",
        FilterSpec {
            tags: vec!["вид".into()],
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("view_before_undo");
    drop(conn);

    bot.press("📌 Виды").await;
    bot.press("Вид до отмены").await;
    bot.press(ru::BULK_SELECT_BUTTON).await;
    bot.press("☑️ Все (1)").await;
    bot.press(ru::BULK_DUE_BUTTON).await;
    bot.press(ru::BULK_DUE_TODAY_BUTTON).await;
    bot.assert_screen_contains("Перенесено: 1");
    bot.assert_has_button(ru::BULK_UNDO_BUTTON);

    let mut conn = db.pool.acquire().await.expect("conn");
    saved_views::delete(
        &mut conn,
        hh.household_id,
        view_before_undo.id,
        Some(hh.owner_id),
    )
    .await
    .expect("delete view_before_undo");
    drop(conn);

    bot.press(ru::BULK_UNDO_BUTTON).await;
    bot.assert_screen_contains("Отменено: 1");
    bot.assert_has_button("📌 Виды");

    let mut conn = db.pool.acquire().await.expect("conn");
    let undone_task = items::get(&mut conn, hh.household_id, task_a.id)
        .await
        .expect("task_a after undo");
    assert_eq!(
        undone_task.due_date,
        Some(tomorrow),
        "DB undo must NOT be rolled back when back SavedView is deleted"
    );

    // 5. TaskList заархивирован ПОСЛЕ входа в выбор (задача перенесена в другой видимый список),
    // ПЕРЕД применением действия: `resolve_safe_back` (ветка `Screen::List`) возвращает в Menu
    // с баннером итога, а изменение в БД сохраняется.
    let arch_before_apply = lists::create(
        &mut conn,
        hh.household_id,
        ListKind::Tasks,
        "Архив до применения",
        now,
    )
    .await
    .expect("arch_before_apply");
    drop(conn);

    let mut list_task = new_item(arch_before_apply.id, "Задача из архивируемого списка");
    list_task.due_date = Some(seed_yesterday);
    let list_task = create_item(&db.pool, &hh, arch_before_apply.id, &hh.owner(), list_task).await;
    let now = Utc::now() + Duration::seconds(1);
    bot.freeze_at(now);
    let tomorrow = now.with_timezone(&moscow).date_naive() + Duration::days(1);

    bot.text("/menu").await;
    bot.press("🗂 Все списки").await;
    bot.press("Архив до применения").await;
    bot.press(ru::BULK_SELECT_BUTTON).await;
    bot.press("☑️ Все (1)").await;
    bot.press(ru::BULK_DUE_BUTTON).await;

    let mut conn = db.pool.acquire().await.expect("conn");
    items::update(
        &mut conn,
        hh.household_id,
        &hh.owner(),
        list_task.id,
        list_task.version,
        ItemPatch {
            list_id: Some(hh.tasks_list_id),
            ..ItemPatch::default()
        },
        "Europe/Moscow",
        now,
    )
    .await
    .expect("move list_task out before archiving");
    lists::update(
        &mut conn,
        hh.household_id,
        arch_before_apply.id,
        None,
        Some(true),
        true,
        now,
    )
    .await
    .expect("archive arch_before_apply");
    drop(conn);

    bot.press(ru::BULK_DUE_TOMORROW_BUTTON).await;
    bot.assert_screen_contains("Перенесено: 1");
    bot.assert_has_button("📌 Виды");
    bot.assert_has_button(ru::BULK_UNDO_BUTTON);

    let mut conn = db.pool.acquire().await.expect("conn");
    let persisted_list_task = items::get(&mut conn, hh.household_id, list_task.id)
        .await
        .expect("list_task persisted");
    assert_eq!(
        persisted_list_task.due_date,
        Some(tomorrow),
        "DB update must NOT be rolled back when back TaskList is archived"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn free_text_blocked_in_bulk_select_and_form_ttl_expiry() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Петя").await;
    let hh = household_for(&db.pool, bot.chat).await;
    bot.freeze_at(bot.now);

    create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &hh.owner(),
        new_item(hh.tasks_list_id, "Первая задача"),
    )
    .await;
    create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &hh.owner(),
        new_item(hh.tasks_list_id, "Вторая задача"),
    )
    .await;

    bot.press("📋 Задачи").await;
    bot.press(ru::BULK_SELECT_BUTTON).await;
    bot.assert_screen_contains("Выбор · Выбрано: 0 из 2");

    // 1. Текст на шаге Selecting блокируется баннером, форма остаётся на экране, задача/черновик не создаются.
    bot.text("купить молоко завтра").await;
    let blocked_selecting = bot.screen();
    assert!(
        blocked_selecting.contains(ru::BULK_BLOCKED_BANNER),
        "Selecting step must show bulk blocked banner:\n{blocked_selecting}"
    );
    assert!(
        blocked_selecting.contains("Выбор · Выбрано: 0 из 2"),
        "BulkSelect must remain on screen:\n{blocked_selecting}"
    );
    assert!(
        !blocked_selecting.contains("купить молоко завтра"),
        "free text must not be parsed:\n{blocked_selecting}"
    );

    // 2. Текст на подшаге (PickDue) также блокируется баннером, форма остаётся на подшаге.
    bot.press("☑️ Все (2)").await;
    bot.press(ru::BULK_DUE_BUTTON).await;
    bot.assert_screen_contains("Перенести срок");

    bot.text("позвонить врачу").await;
    let blocked_substep = bot.screen();
    assert!(
        blocked_substep.contains(ru::BULK_BLOCKED_BANNER),
        "PickDue substep must show bulk blocked banner:\n{blocked_substep}"
    );
    assert!(
        blocked_substep.contains("Перенести срок"),
        "PickDue substep must remain on screen:\n{blocked_substep}"
    );
    assert!(
        !blocked_substep.contains("позвонить врачу"),
        "free text on substep must not be parsed:\n{blocked_substep}"
    );

    // Ни одной лишней задачи или черновика не создалось.
    let item_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(hh.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("item_count");
    assert_eq!(
        item_count, 2,
        "no items should be created from blocked text"
    );

    // 3. После истечения FORM_TTL (> 15 минут) отправка текста переводит в штатный forms::expired.
    bot.advance(Duration::minutes(16));
    bot.text("текст после ttl").await;
    bot.assert_screen_contains("Форма устарела");
    bot.assert_has_button("📌 Виды");

    let item_count_after_ttl: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM items WHERE household_id = $1 AND deleted_at IS NULL",
    )
    .bind(hh.household_id)
    .fetch_one(&db.pool)
    .await
    .expect("item_count_after_ttl");
    assert_eq!(
        item_count_after_ttl, 2,
        "expired form text must not create an item"
    );
}
