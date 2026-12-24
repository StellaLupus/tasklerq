//! Интеграционные E2E-тесты Telegram UI для категорий покупок, профилей
//! магазинов, памяти автокатегоризации и шага `Step::Category` в редакторе.

use std::sync::Arc;

use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::support;
use support::telegram::{FakeTelegram, Harness, buttons};
use support::{TestHousehold, create_item, db, new_item, next_telegram_id};
use tasklerq::config::{DEFAULT_DAILY_QUOTA, TenancyMode};
use tasklerq::domain::models::{Actor, Field, ListKind, UserRole};
use tasklerq::llm::{LlmError, LlmHandle, LlmSnapshot};
use tasklerq::security_audit::Audit;
use tasklerq::storage::repositories::{items, lists, shopping};
use tasklerq::telegram::bot::Bot;
use tasklerq::telegram::capture_worker::{CaptureWorker, Pass};

type StubAi = support::llm::BackendDouble;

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

struct CaptureStand {
    bot: Harness,
    worker: CaptureWorker,
    ai: Arc<StubAi>,
}

async fn capture_stand(pool: &PgPool, answers: Vec<Result<Value, LlmError>>) -> CaptureStand {
    let id = next_telegram_id();
    let ai = StubAi::new(answers);
    let chain = Arc::new(support::llm::chain(ai.clone(), None));
    let llm = LlmHandle::new(LlmSnapshot::for_tests_without_settings(
        Some(chain),
        DEFAULT_DAILY_QUOTA,
    ));
    let handler = Bot::new("tasklerqbot")
        .with_llm(llm.clone())
        .with_tenancy(TenancyMode::Multi);
    let mut bot = Harness::with_handler(pool, id, Arc::new(handler.clone()), FakeTelegram::new());
    bot.text("/start").await;
    bot.text("Семья").await;
    bot.press("Москва").await;
    bot.press("меню").await;

    let worker = CaptureWorker::new(
        pool.clone(),
        llm,
        handler,
        Arc::new(Notify::new()),
        Audit::new(pool.clone()),
    )
    .only_chat(id);
    CaptureStand { bot, worker, ai }
}

impl CaptureStand {
    async fn capture(&mut self, text: &str) {
        self.bot.text(text).await;
        let pass = self
            .worker
            .run_once(self.bot.now)
            .await
            .expect("worker pass");
        self.bot.deliver().await;
        assert_eq!(pass, Pass::Drafted);
    }

    async fn jobs(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM capture_jobs WHERE chat_id = $1")
            .bind(self.bot.chat)
            .fetch_one(&self.bot.pool)
            .await
            .expect("count jobs")
    }
}

fn count_checkbox_buttons(html: &str) -> usize {
    buttons(html)
        .into_iter()
        .filter(|(label, _)| label.starts_with("☐ ") || label.starts_with("☑ "))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_grouping_default_and_store_modes_with_unconfigured_category() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Алексей").await;
    let hh = household_for(&db.pool, bot.chat).await;
    let actor = Actor::user(hh.owner_id, UserRole::Owner);

    let cats = {
        let mut conn = db.pool.acquire().await.expect("conn");
        shopping::list_categories(&mut conn, hh.household_id)
            .await
            .expect("categories")
    };
    let veggies = cats
        .iter()
        .find(|c| c.name == "Овощи и фрукты")
        .expect("veggies");
    let dairy = cats
        .iter()
        .find(|c| c.name == "Молочное и яйца")
        .expect("dairy");
    let bread = cats
        .iter()
        .find(|c| c.name == "Хлеб и выпечка")
        .expect("bread");

    // Открытые позиции в трёх отделах + без категории.
    let mut apples = new_item(hh.shopping_list_id, "Яблоки");
    apples.category_id = Field::Value(veggies.id);
    create_item(&db.pool, &hh, hh.shopping_list_id, &actor, apples).await;

    let mut milk = new_item(hh.shopping_list_id, "Молоко");
    milk.category_id = Field::Value(dairy.id);
    create_item(&db.pool, &hh, hh.shopping_list_id, &actor, milk).await;

    let mut loaf = new_item(hh.shopping_list_id, "Батон");
    loaf.category_id = Field::Value(bread.id);
    create_item(&db.pool, &hh, hh.shopping_list_id, &actor, loaf).await;

    create_item(
        &db.pool,
        &hh,
        hh.shopping_list_id,
        &actor,
        new_item(hh.shopping_list_id, "Губки"),
    )
    .await;

    // Две купленные позиции из разных отделов должны попасть в плоский блок «Куплено».
    let mut done_cheese = new_item(hh.shopping_list_id, "Сыр");
    done_cheese.category_id = Field::Value(dairy.id);
    let done_cheese = create_item(&db.pool, &hh, hh.shopping_list_id, &actor, done_cheese).await;

    let mut done_bun = new_item(hh.shopping_list_id, "Булочка");
    done_bun.category_id = Field::Value(bread.id);
    let done_bun = create_item(&db.pool, &hh, hh.shopping_list_id, &actor, done_bun).await;

    sqlx::query("UPDATE items SET status = 'done', completed_at = now() WHERE id = ANY($1)")
        .bind(vec![done_cheese.id, done_bun.id])
        .execute(&db.pool)
        .await
        .expect("mark done");

    // 1. Режим по умолчанию (Category): точный порядок заголовков отделов и плоский «Куплено».
    bot.press("Покупки").await;
    let screen = bot.screen();
    bot.assert_has_button("🗂 По отделам");
    let veggies_pos = screen
        .find("<b>Овощи и фрукты</b>")
        .expect("veggies heading");
    let dairy_pos = screen
        .find("<b>Молочное и яйца</b>")
        .expect("dairy heading");
    let bread_pos = screen.find("<b>Хлеб и выпечка</b>").expect("bread heading");
    let none_pos = screen
        .find("<b>Без категории</b>")
        .expect("no category heading");
    let done_pos = screen.find("<b>Куплено</b>").expect("done heading");
    assert!(
        veggies_pos < dairy_pos
            && dairy_pos < bread_pos
            && bread_pos < none_pos
            && none_pos < done_pos,
        "unexpected heading order:\n{screen}"
    );
    let after_done = &screen[done_pos..];
    assert!(after_done.contains("☑ Сыр"), "{after_done}");
    assert!(after_done.contains("☑ Булочка"), "{after_done}");
    assert!(
        !after_done.contains("<b>Молочное и яйца</b>")
            && !after_done.contains("<b>Хлеб и выпечка</b>"),
        "done section must stay flat without category headers:\n{after_done}"
    );

    // 2. Переключение в режим Default: «<b>Купить</b>» и кнопка «↕ По порядку».
    bot.press("🗂 По отделам").await;
    bot.press("↕ По порядку").await;
    let default_screen = bot.screen();
    bot.assert_has_button("↕ По порядку");
    assert!(default_screen.contains("<b>Купить</b>"), "{default_screen}");
    assert!(
        !default_screen.contains("<b>Без категории</b>"),
        "{default_screen}"
    );
    assert!(
        !default_screen.contains("<b>Молочное и яйца</b>"),
        "{default_screen}"
    );
    assert!(
        default_screen.contains("<b>Куплено</b>"),
        "{default_screen}"
    );

    // 3. Режим Store(id): настроенный порядок магазина + новый/ненастроенный отдел
    // после настроенных и перед «Без категории».
    let zoo_cat = {
        let mut conn = db.pool.acquire().await.expect("conn");
        let store = shopping::create_store(&mut conn, hh.household_id, "Пятёрочка", Utc::now())
            .await
            .expect("create store");
        shopping::set_store_order(
            &mut conn,
            hh.household_id,
            store.id,
            &[bread.id, dairy.id],
            Utc::now(),
        )
        .await
        .expect("set store order");
        shopping::create_category(&mut conn, hh.household_id, "Зоотовары", Utc::now())
            .await
            .expect("create zoo")
    };

    let mut cat_food = new_item(hh.shopping_list_id, "Корм для кота");
    cat_food.category_id = Field::Value(zoo_cat.id);
    create_item(&db.pool, &hh, hh.shopping_list_id, &actor, cat_food).await;

    bot.press("↕ По порядку").await;
    bot.press("🏪 Пятёрочка").await;
    let store_screen = bot.screen();
    bot.assert_has_button("🏪 Пятёрочка");

    let s_bread = store_screen
        .find("<b>Хлеб и выпечка</b>")
        .expect("bread heading");
    let s_dairy = store_screen
        .find("<b>Молочное и яйца</b>")
        .expect("dairy heading");
    let s_veggies = store_screen
        .find("<b>Овощи и фрукты</b>")
        .expect("unconfigured veggies heading");
    let s_zoo = store_screen
        .find("<b>Зоотовары</b>")
        .expect("new unconfigured zoo heading");
    let s_none = store_screen
        .find("<b>Без категории</b>")
        .expect("no category heading");
    let s_done = store_screen.find("<b>Куплено</b>").expect("done heading");
    assert!(
        s_bread < s_dairy
            && s_dairy < s_veggies
            && s_veggies < s_zoo
            && s_zoo < s_none
            && s_none < s_done,
        "store order must put configured categories first, then unconfigured/new, then no-category, then flat done:\n{store_screen}"
    );
    let store_after_done = &store_screen[s_done..];
    assert!(store_after_done.contains("☑ Сыр"), "{store_after_done}");
    assert!(store_after_done.contains("☑ Булочка"), "{store_after_done}");
    assert!(
        !store_after_done.contains("<b>Молочное и яйца</b>")
            && !store_after_done.contains("<b>Хлеб и выпечка</b>"),
        "done section in store mode must stay flat without category headers:\n{store_after_done}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_shopping_list_has_mode_button_and_opens_shopping_mode() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Алексей").await;

    bot.press("Покупки").await;
    bot.assert_screen_contains("Список покупок пуст");
    bot.assert_has_button("🗂 По отделам");

    // Открытие Screen::ShoppingMode прямо с пустого списка покупок.
    bot.press("🗂 По отделам").await;
    bot.assert_screen_contains("Сортировка");
    bot.assert_has_button("✓ 🗂 По отделам");
    bot.assert_has_button("↕ По порядку");
    bot.assert_has_button("⚙️ Магазины и отделы");

    // Переключение режима на пустом списке сразу перерисовывает пустой список в новом режиме.
    bot.press("↕ По порядку").await;
    bot.assert_screen_contains("Список покупок пуст");
    bot.assert_has_button("↕ По порядку");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shopping_paginates_by_16_and_checklist_stays_flat_by_8_without_mode_button() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Алексей").await;
    let hh = household_for(&db.pool, bot.chat).await;
    let actor = Actor::user(hh.owner_id, UserRole::Owner);

    // 20 открытых позиций покупок → 16 на 1-й странице, 4 на 2-й.
    for n in 1..=20 {
        create_item(
            &db.pool,
            &hh,
            hh.shopping_list_id,
            &actor,
            new_item(hh.shopping_list_id, &format!("Товар {n:02}")),
        )
        .await;
    }

    bot.press("Покупки").await;
    let page1 = bot.screen();
    assert!(page1.contains("Страница 1 из 2"), "{page1}");
    assert_eq!(count_checkbox_buttons(&page1), 16, "{page1}");
    bot.assert_has_button("🗂 По отделам");

    bot.press("→").await;
    let page2 = bot.screen();
    assert!(page2.contains("Страница 2 из 2"), "{page2}");
    assert_eq!(count_checkbox_buttons(&page2), 4, "{page2}");

    // Чек-лист с 10 позициями → плоский вид, пагинация по 8 (8 + 2), без заголовков отделов и без кнопки режима.
    let checklist = {
        let mut conn = db.pool.acquire().await.expect("conn");
        lists::create(
            &mut conn,
            hh.household_id,
            ListKind::Checklist,
            "Дача",
            Utc::now(),
        )
        .await
        .expect("checklist")
    };
    for n in 1..=10 {
        create_item(
            &db.pool,
            &hh,
            checklist.id,
            &actor,
            new_item(checklist.id, &format!("Чек {n:02}")),
        )
        .await;
    }

    bot.text("/start").await;
    bot.press("Все списки").await;
    bot.press("Дача").await;
    let cl_page1 = bot.screen();
    assert!(cl_page1.contains("<b>Купить</b>"), "{cl_page1}");
    assert!(!cl_page1.contains("Без категории"), "{cl_page1}");
    assert!(!cl_page1.contains("По отделам"), "{cl_page1}");
    assert!(!cl_page1.contains("По порядку"), "{cl_page1}");
    assert!(cl_page1.contains("Страница 1 из 2"), "{cl_page1}");
    assert_eq!(count_checkbox_buttons(&cl_page1), 8, "{cl_page1}");

    bot.press("→").await;
    let cl_page2 = bot.screen();
    assert!(cl_page2.contains("Страница 2 из 2"), "{cl_page2}");
    assert_eq!(count_checkbox_buttons(&cl_page2), 2, "{cl_page2}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn personal_store_selection_for_two_members_and_degradation_on_delete() {
    let db = db().await;
    let mut owner = onboarded(&db.pool, "Пётр").await;
    let mut member = invite(&mut owner, &db.pool, "Мария").await;
    let hh = household_for(&db.pool, owner.chat).await;
    let actor = Actor::user(hh.owner_id, UserRole::Owner);

    let cats = {
        let mut conn = db.pool.acquire().await.expect("conn");
        shopping::list_categories(&mut conn, hh.household_id)
            .await
            .expect("categories")
    };
    let dairy = cats
        .iter()
        .find(|c| c.name == "Молочное и яйца")
        .expect("dairy");
    let bread = cats
        .iter()
        .find(|c| c.name == "Хлеб и выпечка")
        .expect("bread");

    {
        let mut conn = db.pool.acquire().await.expect("conn");
        let store = shopping::create_store(&mut conn, hh.household_id, "Пятёрочка", Utc::now())
            .await
            .expect("store");
        shopping::set_store_order(
            &mut conn,
            hh.household_id,
            store.id,
            &[bread.id, dairy.id],
            Utc::now(),
        )
        .await
        .expect("order");
    }

    let mut milk = new_item(hh.shopping_list_id, "Молоко");
    milk.category_id = Field::Value(dairy.id);
    create_item(&db.pool, &hh, hh.shopping_list_id, &actor, milk).await;

    let mut loaf = new_item(hh.shopping_list_id, "Батон");
    loaf.category_id = Field::Value(bread.id);
    create_item(&db.pool, &hh, hh.shopping_list_id, &actor, loaf).await;

    // Владелец выбирает «Пятёрочка»: в том же апдейте рендерится новый режим.
    owner.press("Покупки").await;
    owner.press("🗂 По отделам").await;
    owner.press("🏪 Пятёрочка").await;
    let owner_screen = owner.screen();
    owner.assert_has_button("🏪 Пятёрочка");
    assert!(
        owner_screen.find("<b>Хлеб и выпечка</b>").expect("bread")
            < owner_screen.find("<b>Молочное и яйца</b>").expect("dairy"),
        "owner must immediately see store order:\n{owner_screen}"
    );

    // Второй участник (member) остаётся в своём режиме «По отделам».
    member.press("Покупки").await;
    let member_screen = member.screen();
    member.assert_has_button("🗂 По отделам");
    assert!(
        member_screen.find("<b>Молочное и яйца</b>").expect("dairy")
            < member_screen.find("<b>Хлеб и выпечка</b>").expect("bread"),
        "member must keep default category order:\n{member_screen}"
    );

    // Режим владельца переживает возврат в меню и повторное открытие списка.
    owner.press("Назад").await;
    owner.press("Покупки").await;
    let reopened = owner.screen();
    owner.assert_has_button("🏪 Пятёрочка");
    assert!(
        reopened.find("<b>Хлеб и выпечка</b>").expect("bread")
            < reopened.find("<b>Молочное и яйца</b>").expect("dairy"),
        "store mode must persist after returning to menu:\n{reopened}"
    );

    // Второй участник удаляет магазин «Пятёрочка».
    member.press("Назад").await;
    member.press("Настройки").await;
    member.press("🛒 Магазины и отделы").await;
    member.press("Магазины").await;
    member.press("Пятёрочка").await;
    member.press("🗑 Удалить").await;
    member.press("🗑 Да, удалить").await;
    member.assert_screen_contains("Магазин удалён.");

    // У владельца список покупок мягко деградирует в «По отделам» без ошибки.
    owner.press("Назад").await;
    owner.press("Покупки").await;
    let degraded = owner.screen();
    owner.assert_has_button("🗂 По отделам");
    assert!(
        degraded.find("<b>Молочное и яйца</b>").expect("dairy")
            < degraded.find("<b>Хлеб и выпечка</b>").expect("bread"),
        "deleted store must gracefully degrade to default category order:\n{degraded}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manage_categories_and_stores_duplicates_delete_and_materialized_store_reorder() {
    let db = db().await;
    let mut owner = onboarded(&db.pool, "Пётр").await;
    let mut member = invite(&mut owner, &db.pool, "Мария").await;
    let hh = household_for(&db.pool, owner.chat).await;

    // 1. Вход из «⚙️ Настройки» → «🛒 Магазины и отделы» доступен обоим ролям.
    owner.press("Настройки").await;
    owner.assert_has_button("🛒 Магазины и отделы");
    owner.press("🛒 Магазины и отделы").await;
    owner.assert_screen_contains("Настройки › Магазины и отделы");

    member.press("Настройки").await;
    member.assert_has_button("🛒 Магазины и отделы");
    member.press("🛒 Магазины и отделы").await;
    member.assert_screen_contains("Настройки › Магазины и отделы");

    // 2. Создание отдела с дубликатом имени (без 25P02) и последующим успешным вводом.
    member.press("Отделы").await;
    member.press("➕ Новый отдел").await;
    member.text("аптека").await;
    member.assert_screen_contains("Отдел с таким названием уже есть.");
    member.assert_screen_contains("Напишите название отдела");
    member.text("Зоотовары").await;
    member.assert_screen_contains("Отдел создан.");
    member.assert_screen_contains("Отделы · 12");

    // 3. Переименование отдела с дубликатом имени и последующим успешным вводом + перестановка и удаление.
    member.press("→").await;
    member.press("Зоотовары").await;
    member.press("✏️ Переименовать").await;
    member.text("Аптека").await;
    member.assert_screen_contains("Отдел с таким названием уже есть.");
    member.assert_screen_contains("Напишите название отдела");
    member.text("Зоомагазин").await;
    member.assert_screen_contains("Отдел переименован.");
    member.assert_screen_contains("Зоомагазин");

    member.assert_screen_contains("Позиция: 12 из 12");
    member.press("⬆️ Выше").await;
    member.assert_screen_contains("Позиция: 11 из 12");
    member.press("⬇️ Ниже").await;
    member.assert_screen_contains("Позиция: 12 из 12");

    member.press("🗑 Удалить").await;
    member.assert_screen_contains("Удалить отдел");
    member.press("🗑 Да, удалить").await;
    member.assert_screen_contains("Отдел удалён.");
    member.assert_screen_contains("Отделы · 11");

    // 4. Создание и переименование магазина с дубликатом имени + удаление с подтверждением.
    member.press("Назад").await;
    member.press("Магазины").await;
    member.press("➕ Новый магазин").await;
    member.text("Пятёрочка").await;
    member.assert_screen_contains("Магазин создан.");

    member.press("➕ Новый магазин").await;
    member.text("пятёрочка").await;
    member.assert_screen_contains("Магазин с таким названием уже есть.");
    member.assert_screen_contains("Напишите название магазина");
    member.text("ВкусВилл").await;
    member.assert_screen_contains("Магазин создан.");
    member.assert_screen_contains("Магазины · 2");

    member.press("ВкусВилл").await;
    member.press("✏️ Переименовать").await;
    member.text("Пятёрочка").await;
    member.assert_screen_contains("Магазин с таким названием уже есть.");
    member.assert_screen_contains("Напишите название магазина");
    member.text("Лента").await;
    member.assert_screen_contains("Магазин переименован.");
    member.assert_screen_contains("Лента");

    member.press("🗑 Удалить").await;
    member.assert_screen_contains("Удалить магазин");
    member.press("🗑 Да, удалить").await;
    member.assert_screen_contains("Магазин удалён.");
    member.assert_screen_contains("Магазины · 1");

    // 5. Сдвиг вниз последнего настроенного отдела ниже ненастроенных (материализация порядка).
    let (store_id, cat0, cat1, cat2) = {
        let mut conn = db.pool.acquire().await.expect("conn");
        let stores = shopping::list_stores(&mut conn, hh.household_id)
            .await
            .expect("stores");
        let cats = shopping::list_categories(&mut conn, hh.household_id)
            .await
            .expect("cats");
        // Настраиваем только первые 2 отдела из 11; остальные 9 — ненастроенные.
        shopping::set_store_order(
            &mut conn,
            hh.household_id,
            stores[0].id,
            &[cats[0].id, cats[1].id],
            Utc::now(),
        )
        .await
        .expect("partial order");
        (
            stores[0].id,
            cats[0].clone(),
            cats[1].clone(),
            cats[2].clone(),
        )
    };

    member.press("Пятёрочка").await;
    member.press("📋 Порядок отделов").await;
    member.press(&format!("2. {}", cat1.name)).await;
    member.press("⬇️ Ниже").await;
    member.assert_screen_contains(&format!("● 3. {}", cat1.name));

    // Проверяем материализованный полный порядок в БД.
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        let store = shopping::get_store(&mut conn, hh.household_id, store_id)
            .await
            .expect("store");
        assert_eq!(
            store.category_ids.len(),
            11,
            "store order must be materialized to all categories"
        );
        assert_eq!(store.category_ids[0], cat0.id);
        assert_eq!(store.category_ids[1], cat2.id);
        assert_eq!(store.category_ids[2], cat1.id);
    }

    // Сдвиг обратно вверх.
    member.press("⬆️ Выше").await;
    member.assert_screen_contains(&format!("● 2. {}", cat1.name));
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        let store = shopping::get_store(&mut conn, hh.household_id, store_id)
            .await
            .expect("store");
        assert_eq!(store.category_ids[1], cat1.id);
        assert_eq!(store.category_ids[2], cat2.id);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn card_category_learns_and_clears_memory_and_is_absent_on_done_and_other_kinds() {
    let db = db().await;
    let mut bot = onboarded(&db.pool, "Алексей").await;
    let hh = household_for(&db.pool, bot.chat).await;
    let actor = Actor::user(hh.owner_id, UserRole::Owner);

    let frozen = {
        let mut conn = db.pool.acquire().await.expect("conn");
        shopping::list_categories(&mut conn, hh.household_id)
            .await
            .expect("cats")
            .into_iter()
            .find(|c| c.name == "Заморозка")
            .expect("frozen")
    };

    let created = create_item(
        &db.pool,
        &hh,
        hh.shopping_list_id,
        &actor,
        new_item(hh.shopping_list_id, "Сырники"),
    )
    .await;

    // 1. Открытая карточка покупки → [🗂 Категория] → выбор «Заморозка» обучает память.
    bot.press("Покупки").await;
    bot.press("Править").await;
    bot.press("Сырники").await;
    bot.assert_has_button("🗂 Категория");
    bot.press("🗂 Категория").await;
    bot.press("Заморозка").await;
    bot.assert_screen_contains("Отдел обновлён.");
    bot.assert_screen_contains("🗂 Отдел: Заморозка");

    // Отмечаем первую позицию купленной и проверяем, что на done-карточке отдел есть,
    // а кнопки «🗂 Категория» нет.
    bot.press("Куплено").await;
    bot.press("Сырники").await;
    bot.assert_screen_contains("✅ Выполнено");
    bot.assert_screen_contains("🗂 Отдел: Заморозка");
    assert!(
        bot.find_button("🗂 Категория").is_none(),
        "done shopping card must not show category button:\n{}",
        bot.screen()
    );

    // 2. Прямое добавление «сырники» на списке покупок автоматически получает «Заморозка».
    bot.press("Назад").await;
    bot.press("Закончить правку").await;
    bot.text("сырники").await;
    let auto_item = {
        let mut conn = db.pool.acquire().await.expect("conn");
        items::list_by_list(&mut conn, hh.household_id, hh.shopping_list_id)
            .await
            .expect("items")
            .into_iter()
            .find(|i| i.id != created.id && i.title.to_lowercase() == "сырники")
            .expect("auto-categorized item")
    };
    assert_eq!(auto_item.category_id, Some(frozen.id));

    // 3. [✖ Без категории] снимает отдел и очищает память.
    bot.press("Править").await;
    bot.press("☐ сырники").await;
    bot.press("🗂 Категория").await;
    bot.press("✖ Без категории").await;
    bot.assert_screen_contains("Категория снята.");
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        let cleared = items::get(&mut conn, hh.household_id, auto_item.id)
            .await
            .expect("cleared item");
        assert_eq!(cleared.category_id, None);
    }

    // Отмечаем купленной и добавляем снова: память очищена → category_id == None.
    bot.press("Куплено").await;
    bot.press("Закончить правку").await;
    bot.text("сырники").await;
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        let third = items::list_by_list(&mut conn, hh.household_id, hh.shopping_list_id)
            .await
            .expect("items")
            .into_iter()
            .find(|i| i.id != created.id && i.id != auto_item.id)
            .expect("third item");
        assert_eq!(
            third.category_id, None,
            "clearing category must also clear household memory"
        );
    }

    // 4. На карточках Checklist, Tasks и Events кнопки «🗂 Категория» нет.
    let checklist = {
        let mut conn = db.pool.acquire().await.expect("conn");
        lists::create(
            &mut conn,
            hh.household_id,
            ListKind::Checklist,
            "В дорогу",
            Utc::now(),
        )
        .await
        .expect("checklist")
    };
    create_item(
        &db.pool,
        &hh,
        checklist.id,
        &actor,
        new_item(checklist.id, "Паспорт"),
    )
    .await;
    create_item(
        &db.pool,
        &hh,
        hh.tasks_list_id,
        &actor,
        new_item(hh.tasks_list_id, "Позвонить врачу"),
    )
    .await;
    let mut ev = new_item(hh.events_list_id, "Созвон");
    ev.due_date = Some(Utc::now().date_naive() + chrono::Duration::days(1));
    create_item(&db.pool, &hh, hh.events_list_id, &actor, ev).await;

    // Checklist card.
    bot.text("/start").await;
    bot.press("Все списки").await;
    bot.press("В дорогу").await;
    bot.press("Править").await;
    bot.press("Паспорт").await;
    assert!(
        bot.find_button("🗂 Категория").is_none(),
        "checklist card must not show category button:\n{}",
        bot.screen()
    );

    // Tasks card.
    bot.text("/start").await;
    bot.press("Задачи").await;
    bot.press("Позвонить врачу").await;
    assert!(
        bot.find_button("🗂 Категория").is_none(),
        "task card must not show category button:\n{}",
        bot.screen()
    );

    // Events card.
    bot.text("/start").await;
    bot.press("Все списки").await;
    bot.press("Календарь").await;
    bot.press("Созвон").await;
    assert!(
        bot.find_button("🗂 Категория").is_none(),
        "event card must not show category button:\n{}",
        bot.screen()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_step_category_paginated_for_new_item_draft_and_switch_list_to_checklist() {
    let db = db().await;
    let draft_answer = json!({"items": [support::llm::v4::shopping("Пластырь")]});
    let mut stand = capture_stand(&db.pool, vec![Ok(draft_answer)]).await;
    let hh = household_for(&db.pool, stand.bot.chat).await;

    let cats = {
        let mut conn = db.pool.acquire().await.expect("conn");
        shopping::list_categories(&mut conn, hh.household_id)
            .await
            .expect("cats")
    };
    let pharmacy = cats.iter().find(|c| c.name == "Аптека").expect("pharmacy");
    let hygiene = cats
        .iter()
        .find(|c| c.name == "Гигиена и уход")
        .expect("hygiene");

    // 1. EditorTarget::New — пагинированный Step::Category (переход на 2-ю страницу).
    stand.bot.press("Покупки").await;
    stand.bot.press("Добавить").await;
    stand.bot.text("Витамины").await;
    stand.bot.press("🗂 Отдел").await;
    stand.bot.assert_screen_contains("Страница 1 из 2");
    stand.bot.press("→").await;
    stand.bot.assert_screen_contains("Страница 2 из 2");
    stand.bot.press("Аптека").await;
    stand.bot.assert_screen_contains("Отдел: Аптека");
    stand.bot.press("Сохранить").await;

    let vitamins_id = {
        let mut conn = db.pool.acquire().await.expect("conn");
        let item = items::list_by_list(&mut conn, hh.household_id, hh.shopping_list_id)
            .await
            .expect("items")
            .into_iter()
            .find(|i| i.title == "Витамины")
            .expect("vitamins");
        assert_eq!(item.category_id, Some(pharmacy.id));
        item.id
    };

    // 2. EditorTarget::Item — смена отдела на 2-й странице в редакторе существующей позиции.
    stand.bot.press("Править").await;
    stand.bot.press("Витамины").await;
    stand.bot.press("✏️ Править").await;
    stand.bot.press("🗂 Отдел").await;
    stand.bot.press("→").await;
    stand.bot.press("Гигиена и уход").await;
    stand.bot.assert_screen_contains("Отдел: Гигиена и уход");
    stand.bot.press("Сохранить").await;
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        let item = items::get(&mut conn, hh.household_id, vitamins_id)
            .await
            .expect("vitamins updated");
        assert_eq!(item.category_id, Some(hygiene.id));
    }

    // 3. EditorTarget::DraftItem — правка черновика capture с выбором отдела со 2-й страницы
    // и последующим подтверждением черновика.
    stand.bot.text("/start").await;
    stand.capture("купить пластырь").await;
    stand.bot.press("Изменить 1").await;
    stand.bot.press("🗂 Отдел").await;
    stand.bot.assert_screen_contains("Страница 1 из 2");
    stand.bot.press("→").await;
    stand.bot.assert_screen_contains("Страница 2 из 2");
    stand.bot.press("Аптека").await;
    stand.bot.assert_screen_contains("Отдел: Аптека");
    stand.bot.press("Сохранить").await;
    stand.bot.press("Сохранить всё").await;
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        let plaster = items::list_by_list(&mut conn, hh.household_id, hh.shopping_list_id)
            .await
            .expect("items")
            .into_iter()
            .find(|i| i.title == "Пластырь")
            .expect("plaster saved from draft");
        assert_eq!(plaster.category_id, Some(pharmacy.id));
    }

    // 4. switch_list Shopping -> Checklist сбрасывает отдел, скрывает Step::Category и сохраняет с category_id == None.
    let checklist = {
        let mut conn = db.pool.acquire().await.expect("conn");
        lists::create(
            &mut conn,
            hh.household_id,
            ListKind::Checklist,
            "В дорогу",
            Utc::now(),
        )
        .await
        .expect("checklist")
    };

    stand.bot.text("/start").await;
    stand.bot.press("Покупки").await;
    stand.bot.press("Добавить").await;
    stand.bot.text("Зарядка").await;
    stand.bot.press("🗂 Отдел").await;
    stand.bot.press("→").await;
    stand.bot.press("Аптека").await;
    stand.bot.assert_screen_contains("Отдел: Аптека");

    stand.bot.press("📋 Список").await;
    stand.bot.press("В дорогу").await;
    assert!(
        !stand.bot.screen().contains("Отдел:"),
        "switching to checklist must reset category:\n{}",
        stand.bot.screen()
    );
    assert!(
        !stand.bot.screen().contains("🗂 Отдел"),
        "switching to checklist must hide category step:\n{}",
        stand.bot.screen()
    );

    // Переключение обратно в Shopping до сохранения не должно восстановить сброшенный отдел.
    stand.bot.press("📋 Список").await;
    stand.bot.press("Покупки").await;
    assert!(
        !stand.bot.screen().contains("Отдел: Аптека"),
        "switching back to shopping must not restore reset category_id:\n{}",
        stand.bot.screen()
    );

    stand.bot.press("📋 Список").await;
    stand.bot.press("В дорогу").await;
    stand.bot.press("Сохранить").await;
    {
        let mut conn = db.pool.acquire().await.expect("conn");
        let charger = items::list_by_list(&mut conn, hh.household_id, checklist.id)
            .await
            .expect("checklist items")
            .into_iter()
            .find(|i| i.title == "Зарядка")
            .expect("charger saved in checklist");
        assert_eq!(charger.list_id, checklist.id);
        assert_eq!(charger.category_id, None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn free_text_routing_in_shopping_text_form_and_store_order_screen() {
    let db = db().await;
    let mut stand = capture_stand(&db.pool, vec![]).await;

    stand.bot.press("Настройки").await;
    stand.bot.press("🛒 Магазины и отделы").await;

    // 1. Текст в Form::ShoppingText создаёт и переименовывает отдел, не запуская разбор задач.
    stand.bot.press("Отделы").await;
    stand.bot.press("➕ Новый отдел").await;
    stand.bot.text("Зоотовары").await;
    stand.bot.assert_screen_contains("Отдел создан.");
    assert_eq!(stand.jobs().await, 0);
    assert_eq!(stand.ai.calls(), 0);

    stand.bot.press("→").await;
    stand.bot.press("Зоотовары").await;
    stand.bot.press("✏️ Переименовать").await;
    stand.bot.text("Зоомагазин").await;
    stand.bot.assert_screen_contains("Отдел переименован.");
    assert_eq!(stand.jobs().await, 0);

    // 2. Текст в Form::ShoppingText создаёт и переименовывает магазин, не запуская разбор задач.
    stand.bot.press("Назад").await;
    stand.bot.press("Назад").await;
    stand.bot.press("Магазины").await;
    stand.bot.press("➕ Новый магазин").await;
    stand.bot.text("Пятёрочка").await;
    stand.bot.assert_screen_contains("Магазин создан.");
    assert_eq!(stand.jobs().await, 0);

    stand.bot.press("Пятёрочка").await;
    stand.bot.press("✏️ Переименовать").await;
    stand.bot.text("Лента").await;
    stand.bot.assert_screen_contains("Магазин переименован.");
    assert_eq!(stand.jobs().await, 0);

    // 3. Текст на Screen::ShoppingStoreOrder не запускает разбор, оставляет экран и показывает баннер.
    stand.bot.press("📋 Порядок отделов").await;
    stand.bot.assert_screen_contains("Порядок отделов");
    stand.bot.text("купить молоко завтра").await;
    stand
        .bot
        .assert_screen_contains("Сначала завершите или отмените настройку");
    stand.bot.assert_screen_contains("Порядок отделов");
    assert_eq!(stand.jobs().await, 0);
    assert_eq!(stand.ai.calls(), 0);
}
