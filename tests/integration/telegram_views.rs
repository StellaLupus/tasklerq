//! Интеграционные E2E-тесты Telegram UI для «📌 Виды» и конструктора фильтров.

use crate::support;

use chrono::{Duration, Utc};
use sqlx::PgPool;
use support::telegram::{Harness, button_rows, buttons};
use support::{TestHousehold, create_item, db, new_item, next_telegram_id};
use tasklerq::domain::models::{ItemPriority, ListKind};
use tasklerq::domain::recurrence::parse_timezone;
use tasklerq::domain::search::{FilterSpec, SavedViewScope};
use tasklerq::storage::repositories::{items, lists, saved_views};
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn menu_has_views_button_next_to_settings_and_four_built_in_presets_filter_tasks_only() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Петя").await;
    let hh = household_for(&db.pool, bot.chat).await;
    let now = bot.now;
    let moscow = parse_timezone("Europe/Moscow").expect("moscow tz");
    let today = now.with_timezone(&moscow).date_naive();

    // 1. В главном меню «📌 Виды» в одном ряду с «⚙️ Настройки».
    let rows = button_rows(&bot.screen());
    let has_views_and_settings_row = rows.iter().any(|row| {
        let labels: Vec<&str> = row.iter().map(|(label, _)| label.as_str()).collect();
        labels.iter().any(|l| l.contains("📌 Виды"))
            && labels.iter().any(|l| l.contains("⚙️ Настройки"))
    });
    assert!(
        has_views_and_settings_row,
        "«📌 Виды» and «⚙️ Настройки» must share one row in main menu:\n{}",
        bot.screen()
    );

    // Подготавливаем данные для всех 4 встроенных пресетов.
    let yesterday = today - Duration::days(1);
    let tomorrow = today + Duration::days(1);

    let mut overdue_task = new_item(hh.tasks_list_id, "Просроченный отчёт");
    overdue_task.due_date = Some(yesterday);
    overdue_task.assignee_user_id = Some(hh.owner_id);
    create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), overdue_task).await;

    let mut past_event = new_item(hh.events_list_id, "Прошедший созвон");
    past_event.due_at = Some(now - Duration::hours(24));
    past_event.end_at = Some(now - Duration::hours(23));
    create_item(&db.pool, &hh, hh.events_list_id, &hh.owner(), past_event).await;

    let mut urgent_task = new_item(hh.tasks_list_id, "Срочный звонок");
    urgent_task.priority = ItemPriority::Urgent;
    urgent_task.due_date = Some(tomorrow);
    urgent_task.assignee_user_id = Some(hh.owner_id);
    create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), urgent_task).await;

    let mut high_task = new_item(hh.tasks_list_id, "Важная покупка билетов");
    high_task.priority = ItemPriority::High;
    high_task.due_date = Some(tomorrow);
    high_task.assignee_user_id = Some(hh.owner_id);
    create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), high_task).await;

    let mut normal_task = new_item(hh.tasks_list_id, "Обычное дело");
    normal_task.priority = ItemPriority::Normal;
    normal_task.due_date = Some(tomorrow);
    normal_task.assignee_user_id = Some(hh.owner_id);
    create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), normal_task).await;

    let mut shared_task = new_item(hh.tasks_list_id, "Общая уборка");
    shared_task.due_date = Some(tomorrow);
    shared_task.assignee_user_id = None;
    create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), shared_task).await;

    let mut no_due_task = new_item(hh.tasks_list_id, "Задача без срока");
    no_due_task.assignee_user_id = Some(hh.owner_id);
    create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), no_due_task).await;

    let mut shopping_item = new_item(hh.shopping_list_id, "Молоко из покупок");
    shopping_item.priority = ItemPriority::Urgent;
    shopping_item.due_date = Some(yesterday);
    create_item(
        &db.pool,
        &hh,
        hh.shopping_list_id,
        &hh.owner(),
        shopping_item,
    )
    .await;

    let shopping_no_due = new_item(hh.shopping_list_id, "Хлеб без срока");
    create_item(
        &db.pool,
        &hh,
        hh.shopping_list_id,
        &hh.owner(),
        shopping_no_due,
    )
    .await;

    let mut done_urgent = new_item(hh.tasks_list_id, "Выполненная срочная");
    done_urgent.priority = ItemPriority::Urgent;
    let done_urgent = create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), done_urgent).await;
    let mut conn = db.pool.acquire().await.expect("conn");
    items::complete(
        &mut conn,
        hh.household_id,
        &hh.owner(),
        done_urgent.id,
        None,
        "Europe/Moscow",
        now,
    )
    .await
    .expect("complete done_urgent");
    drop(conn);

    // 2. Вход в «📌 Виды» показывает 4 пресета и «➕ Новый вид».
    bot.press("📌 Виды").await;
    bot.assert_has_button("⏰ Просроченные");
    bot.assert_has_button("🔴 Срочные и важные");
    bot.assert_has_button("👥 Общие");
    bot.assert_has_button("📅 Без срока");
    bot.assert_has_button("➕ Новый вид");

    // 3. «⏰ Просроченные»: просроченная задача без прошедшего события и без покупок.
    bot.press("⏰ Просроченные").await;
    let screen = bot.screen();
    assert!(screen.contains("Просроченный отчёт"), "{screen}");
    assert!(!screen.contains("Прошедший созвон"), "{screen}");
    assert!(!screen.contains("Молоко из покупок"), "{screen}");
    bot.press("⬅️ Назад").await;

    // 4. «🔴 Срочные и важные»: только открытые urgent/high задачи.
    bot.press("🔴 Срочные и важные").await;
    let screen = bot.screen();
    assert!(screen.contains("Срочный звонок"), "{screen}");
    assert!(screen.contains("Важная покупка билетов"), "{screen}");
    assert!(!screen.contains("Обычное дело"), "{screen}");
    assert!(!screen.contains("Выполненная срочная"), "{screen}");
    assert!(!screen.contains("Молоко из покупок"), "{screen}");
    bot.press("⬅️ Назад").await;

    // 5. «👥 Общие»: только общая открытая задача без покупок, событий и назначенных.
    bot.press("👥 Общие").await;
    let screen = bot.screen();
    assert!(screen.contains("Общая уборка"), "{screen}");
    assert!(!screen.contains("Молоко из покупок"), "{screen}");
    assert!(!screen.contains("Прошедший созвон"), "{screen}");
    assert!(!screen.contains("Обычное дело"), "{screen}");
    bot.press("⬅️ Назад").await;

    // 6. «📅 Без срока»: только открытая задача без срока (без покупок, событий и выполненных).
    bot.press("📅 Без срока").await;
    let screen = bot.screen();
    assert!(screen.contains("Задача без срока"), "{screen}");
    assert!(!screen.contains("Молоко из покупок"), "{screen}");
    assert!(!screen.contains("Хлеб без срока"), "{screen}");
    assert!(!screen.contains("Выполненная срочная"), "{screen}");
    assert!(!screen.contains("Прошедший созвон"), "{screen}");
    assert!(!screen.contains("Обычное дело"), "{screen}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_filter_hub_without_q_empty_results_and_pagination_over_50() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Петя").await;
    let hh = household_for(&db.pool, bot.chat).await;

    // 65 открытых задач с тегом «дом» + 1 уникальная задача без тега.
    for idx in 1..=65 {
        let mut task = new_item(hh.tasks_list_id, &format!("Домашнее дело {idx:02}"));
        task.tags = vec!["дом".into()];
        create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), task).await;
    }
    create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &hh.owner(),
        new_item(hh.tasks_list_id, "Уникальная покупка гитары"),
    )
    .await;

    // 1. Прямой ввод текста на «Что ищем?» по-прежнему работает.
    bot.press("🔎 Поиск").await;
    bot.assert_screen_contains("Что ищем?");
    bot.assert_has_button("🎛 Фильтры");
    bot.text("гитары").await;
    bot.assert_screen_contains("Уникальная покупка гитары");
    bot.press("⬅️ Назад").await;

    // 2. Через «🔎 Поиск» → «🎛 Фильтры» настраиваем фильтр по тегу «дом» без q.
    bot.press("🔎 Поиск").await;
    bot.press("🎛 Фильтры").await;
    bot.press("🏷 Теги").await;
    bot.press("дом").await;
    // На шаге выбора тегов должна быть кнопка «Применить», а кнопки «Готово» быть не должно.
    bot.assert_has_button("Применить");
    assert!(
        bot.find_button("Готово").is_none(),
        "must not have «Готово» button:\n{}",
        bot.screen()
    );
    bot.press("Применить").await;
    // На хабе также «Применить» без «Готово».
    bot.assert_has_button("Применить");
    assert!(
        bot.find_button("Готово").is_none(),
        "hub must not have «Готово» button:\n{}",
        bot.screen()
    );
    bot.press("Применить").await;

    // 3. Точное число 65 без потолка 50 и без «или больше», 8 на странице (9 страниц).
    let page1 = bot.screen();
    assert!(page1.contains("Найдено 65 результатов"), "{page1}");
    assert!(!page1.contains("или больше"), "{page1}");
    assert!(page1.contains("Страница 1 из 9"), "{page1}");

    // 4. Переключение статуса на «Выполненные» -> пустая выдача с [🎛 Фильтры] и [💾 Сохранить вид],
    // затем обратно на «Открытые» -> фильтр по тегу «дом» сохраняется.
    bot.press("Выполненные").await;
    let empty = bot.screen();
    assert!(empty.contains("Ничего не нашлось"), "{empty}");
    bot.assert_has_button("🎛 Фильтры");
    bot.assert_has_button("💾 Сохранить вид");

    bot.press("Открытые").await;
    bot.assert_screen_contains("Найдено 65 результатов");
    bot.assert_screen_contains("Страница 1 из 9");

    // 5. Переход на 2-ю страницу, открытие карточки, «✏️ Править», «✖ Отмена», «⬅️ Назад»
    // возвращают ровно 2-ю страницу с тем же фильтром по тегу «дом».
    bot.press("→").await;
    bot.assert_screen_contains("Страница 2 из 9");

    let page2_item_label = buttons(&bot.screen())
        .into_iter()
        .find(|(label, _)| label.contains("Домашнее дело"))
        .expect("task button on page 2")
        .0;
    bot.press(&page2_item_label).await;
    bot.assert_has_button("✏️ Править");

    bot.press("✏️ Править").await;
    bot.press("✖ Отмена").await;
    bot.press("⬅️ Назад").await;

    let restored = bot.screen();
    assert!(
        restored.contains("Страница 2 из 9"),
        "must return to page 2:\n{restored}"
    );
    assert!(
        restored.contains("Найдено 65 результатов"),
        "tag filter must be preserved:\n{restored}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_views_crud_isolation_breadcrumbs_and_stale_archived_list() {
    let db = db().await;
    let mut petya = onboarded(&db.pool, "Петя").await;
    let hh = household_for(&db.pool, petya.chat).await;
    let mut masha = invite(&mut petya, &db.pool, "Маша").await;
    let now = Utc::now();
    let moscow = parse_timezone("Europe/Moscow").expect("moscow tz");
    let today = now.with_timezone(&moscow).date_naive();

    // Создаём 10 срочных задач на через 2 дня (2 страницы в виде «Горящее») + 1 обычную задачу.
    let in_two_days = today + Duration::days(2);
    for idx in 1..=10 {
        let mut task = new_item(hh.tasks_list_id, &format!("Горящая задача {idx:02}"));
        task.priority = ItemPriority::Urgent;
        task.due_date = Some(in_two_days);
        create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), task).await;
    }
    let mut calm = new_item(hh.tasks_list_id, "Спокойная задача");
    calm.priority = ItemPriority::Normal;
    calm.due_date = Some(in_two_days);
    create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), calm).await;

    // 1. Создание семейного вида «Горящее» (urgent + next_7_days) через «💾 Сохранить вид».
    petya.press("📌 Виды").await;
    petya.press("➕ Новый вид").await;
    petya.press("🚦 Приоритет").await;
    petya.press("Срочный").await;
    petya.press("Применить").await;
    petya.press("📅 Срок").await;
    petya.press("На 7 дней").await;
    petya.press("💾 Сохранить вид").await;
    petya.press("Семейный").await;
    petya.text("Горящее").await;

    petya.assert_screen_contains("Горящее");
    petya.assert_screen_contains("Найдено 10 результатов");
    petya.assert_screen_contains("Страница 1 из 2");

    // 2. Создание личного вида у Пети — не виден Маше.
    petya.press("⬅️ Назад").await;
    petya.press("➕ Новый вид").await;
    petya.press("💾 Сохранить вид").await;
    petya.press("Личный").await;
    petya.text("Личное Пети").await;
    petya.press("⬅️ Назад").await;

    // У Маши в «📌 Виды» есть семейный «Горящее» в разделе «Семейные», но нет «Личное Пети».
    masha.press("📌 Виды").await;
    let masha_views = masha.screen();
    assert!(masha_views.contains("Семейные"), "{masha_views}");
    assert!(masha_views.contains("Горящее"), "{masha_views}");
    assert!(
        !masha_views.contains("Личное Пети"),
        "personal view must not leak to another member:\n{masha_views}"
    );

    // 3. Со 2-й страницы «Горящее» открыть карточку -> проверить крошки и [⬅️ Назад]/[🏠 Меню]
    // -> открыть «📅 Срок» (крошки с «Горящее») -> открыть «🗑 Удалить» (крошки с «Горящее»)
    // -> открыть «✏️ Править» (крошки с «Горящее») -> вернуться «⬅️ Назад» на 2-ю страницу «Горящее».
    petya.press("Горящее").await;
    petya.press("→").await;
    petya.assert_screen_contains("Страница 2 из 2");

    let item_btn = buttons(&petya.screen())
        .into_iter()
        .find(|(label, _)| label.contains("Горящая задача"))
        .expect("task on page 2")
        .0;
    petya.press(&item_btn).await;
    petya.assert_screen_contains("<h3>Виды › Горящее ›");
    petya.assert_has_button("⬅️ Назад");
    petya.assert_has_button("🏠 Меню");

    petya.press("📅 Срок").await;
    petya.assert_screen_contains("<h3>Виды › Горящее ›");
    petya.press("⬅️ Назад").await;

    petya.press("🗑 Удалить").await;
    petya.assert_screen_contains("<h3>Виды › Горящее ›");
    petya.press("⬅️ Назад").await;

    petya.press("✏️ Править").await;
    petya.assert_screen_contains("<h3>Виды › Горящее ›");
    petya.press("✖ Отмена").await;

    petya.press("⬅️ Назад").await;
    petya.assert_screen_contains("Горящее");
    petya.assert_screen_contains("Страница 2 из 2");

    // 4. Изменение фильтра семейного вида вторым участником (Машей) и удаление с подтверждением.
    masha.press("Горящее").await;
    masha.press("🎛 Изменить").await;
    masha.press("♻️ Сбросить").await;
    masha.press("🚦 Приоритет").await;
    masha.press("Обычный").await;
    masha.press("Применить").await;
    masha.press("💾 Сохранить").await;

    let updated = masha.screen();
    assert!(updated.contains("Горящее"), "{updated}");
    assert!(updated.contains("Спокойная задача"), "{updated}");
    assert!(!updated.contains("Горящая задача"), "{updated}");

    masha.press("🗑 Удалить").await;
    masha.assert_screen_contains("Удалить «Горящее»?");
    masha.press("🗑 Да, удалить").await;
    let after_delete = masha.screen();
    assert!(
        !after_delete.contains("Горящее"),
        "deleted view must disappear:\n{after_delete}"
    );

    // 5. Вид со ссылкой на позже архивированный список открывается без ошибки с пояснением
    // и кнопками [🎛 Изменить] / [🗑 Удалить].
    let mut conn = db.pool.acquire().await.expect("conn");
    let extra_list = lists::create(&mut conn, hh.household_id, ListKind::Tasks, "Ремонт", now)
        .await
        .expect("extra list");
    saved_views::create(
        &mut conn,
        hh.household_id,
        SavedViewScope::Household,
        None,
        "Старый ремонт",
        FilterSpec {
            list_id: Some(extra_list.id),
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("stale view");
    lists::update(
        &mut conn,
        hh.household_id,
        extra_list.id,
        None,
        Some(true),
        true,
        now,
    )
    .await
    .expect("archive list");
    drop(conn);

    masha.press("⬅️ Назад").await;
    masha.press("📌 Виды").await;
    masha.press("Старый ремонт").await;
    let stale_screen = masha.screen();
    assert!(stale_screen.contains("Старый ремонт"), "{stale_screen}");
    assert!(
        stale_screen.contains("архивированный или удалённый список"),
        "expected stale list notice:\n{stale_screen}"
    );
    masha.assert_has_button("🎛 Изменить");
    masha.assert_has_button("🗑 Удалить");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn free_text_routing_on_saved_view_results_and_filter_builder_banner() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Петя").await;
    let hh = household_for(&db.pool, bot.chat).await;
    let now = Utc::now();

    // Задачи для проверки сохранения фильтра при обновлении q на Screen::Results.
    let mut paint_house = new_item(hh.tasks_list_id, "Покрасить дом");
    paint_house.tags = vec!["дом".into()];
    create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), paint_house).await;

    let mut water_garden = new_item(hh.tasks_list_id, "Полить сад");
    water_garden.tags = vec!["дом".into()];
    create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), water_garden).await;

    let paint_car = new_item(hh.tasks_list_id, "Покрасить машину");
    create_item(&db.pool, &hh, hh.tasks_list_id, &hh.owner(), paint_car).await;

    // Создаём сохранённый вид «Дача».
    let mut conn = db.pool.acquire().await.expect("conn");
    let dacha = saved_views::create(
        &mut conn,
        hh.household_id,
        SavedViewScope::Household,
        None,
        "Дача",
        FilterSpec {
            tags: vec!["дом".into()],
            ..FilterSpec::default()
        },
        now,
    )
    .await
    .expect("dacha view");
    drop(conn);

    // 1. На экране сохранённого вида «Дача» текст уходит в общий разбор / добавление задачи,
    // сам вид не меняется.
    bot.press("📌 Виды").await;
    bot.press("Дача").await;
    bot.assert_screen_contains("Дача");

    bot.text("купить лампочки завтра").await;
    bot.assert_screen_contains("купить лампочки завтра");
    // Отменяем редактор новой задачи и проверяем, что вид «Дача» в БД не изменился.
    bot.press("✖ Отмена").await;
    let mut conn = db.pool.acquire().await.expect("conn");
    let unchanged =
        saved_views::get_visible(&mut conn, hh.household_id, dacha.id, Some(hh.owner_id))
            .await
            .expect("dacha still exists");
    assert_eq!(unchanged.name, "Дача");
    assert_eq!(unchanged.filter.tags, vec!["дом".to_owned()]);
    assert_eq!(unchanged.filter.q, None);
    drop(conn);

    // 2. На Screen::Results с фильтром по тегу «дом» отправка текста обновляет q,
    // сохраняя фильтр по тегу «дом».
    bot.press("🔎 Поиск").await;
    bot.press("🎛 Фильтры").await;
    bot.press("🏷 Теги").await;
    bot.press("дом").await;
    bot.press("Применить").await;
    bot.press("Применить").await;
    bot.assert_screen_contains("Найдено 2 результата");

    bot.text("Покрасить").await;
    let filtered = bot.screen();
    assert!(filtered.contains("Покрасить дом"), "{filtered}");
    assert!(
        !filtered.contains("Покрасить машину"),
        "tag filter must be preserved when updating q:\n{filtered}"
    );
    assert!(
        !filtered.contains("Полить сад"),
        "query q must filter results:\n{filtered}"
    );

    // 3. Внутри Form::FilterBuilder вне шагов ввода текста (на хабе и выборе приоритета)
    // текст не запускает разбор и показывает баннер «Сначала примените или отмените фильтр».
    bot.press("🎛 Фильтры").await;
    bot.text("не должно разбираться на хабе").await;
    let hub_blocked = bot.screen();
    assert!(
        hub_blocked.contains("Сначала примените или отмените фильтр"),
        "hub must show filter blocked banner:\n{hub_blocked}"
    );
    assert!(
        !hub_blocked.contains("не должно разбираться на хабе"),
        "free text must not be parsed on filter hub:\n{hub_blocked}"
    );

    bot.press("🚦 Приоритет").await;
    bot.text("не должно разбираться на приоритете").await;
    let prio_blocked = bot.screen();
    assert!(
        prio_blocked.contains("Сначала примените или отмените фильтр"),
        "priority step must show filter blocked banner:\n{prio_blocked}"
    );
    assert!(
        !prio_blocked.contains("не должно разбираться на приоритете"),
        "free text must not be parsed on priority step:\n{prio_blocked}"
    );
}
