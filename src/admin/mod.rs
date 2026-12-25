//! Административный CLI: токены, household, пользователи, очереди и экспорт.
//!
//! Функции этого модуля работают поверх пула и открывают собственные
//! транзакции; разбор аргументов и вывод находятся в `main.rs`. Webhook
//! вызывается из `main.rs` напрямую через клиент Bot API.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::auth::tokens::{self, IssuedToken};
use crate::config::TenancyMode;
use crate::domain::error::DomainError;
use crate::domain::identity::{AuditEventType, NewMember};
use crate::domain::models::{Actor, ActorType, Household, Item, ListKind, User, UserRole};
use crate::domain::search::{FilterSpec, SavedViewScope};
use crate::storage::repositories::items;
use crate::storage::repositories::tokens::ApiToken;
use crate::storage::repositories::{
    audit, households, lists, members, saved_views, shopping, users,
};
use crate::telegram::queue;

/// Имя участника, если администратор его не указал.
pub const DEFAULT_MEMBER_NAME: &str = "Участник";

/// Отказ домена: Telegram ID пользователя всегда положителен.
///
/// Тот же текст показывает форма консоли для пустого и нечислового ввода,
/// чтобы отказ не зависел от того, где ID не разобрался.
pub const INVALID_TELEGRAM_ID: &str = "telegram id must be a positive integer";

/// Проверить Telegram ID до записи: `0` и отрицательные значения — ошибка ввода.
fn require_positive_telegram_id(telegram_user_id: i64) -> Result<(), DomainError> {
    if telegram_user_id <= 0 {
        return Err(DomainError::Validation(INVALID_TELEGRAM_ID.into()));
    }
    Ok(())
}

/// Максимальный срок токена, дней: десять лет.
pub const MAX_TOKEN_EXPIRY_DAYS: i64 = 3650;

/// Актор административных действий: не пользователь и не интеграция.
pub fn admin_actor() -> Actor {
    Actor::system(ActorType::System)
}

/// Выпустить токен household. Открытое значение возвращается один раз.
pub async fn create_token(
    pool: &PgPool,
    mode: TenancyMode,
    household_id: Option<Uuid>,
    name: &str,
    scopes: &[String],
    expires_in_days: Option<i64>,
    now: DateTime<Utc>,
) -> Result<IssuedToken, DomainError> {
    let expires_at = match expires_in_days {
        Some(days) if (1..=MAX_TOKEN_EXPIRY_DAYS).contains(&days) => Some(
            Duration::try_days(days)
                .and_then(|span| now.checked_add_signed(span))
                .ok_or_else(|| DomainError::Validation("expiry is out of range".into()))?,
        ),
        Some(_) => {
            return Err(DomainError::Validation(format!(
                "expiry must be between 1 and {MAX_TOKEN_EXPIRY_DAYS} days"
            )));
        }
        None => None,
    };

    let mut tx = pool.begin().await?;
    let household = resolve_household(&mut tx, mode, household_id).await?;
    let issued = tokens::issue(
        &mut tx,
        household.id,
        name,
        scopes,
        expires_at,
        &admin_actor(),
        now,
    )
    .await?;
    tx.commit().await?;

    Ok(issued)
}

/// Выпустить токен мастером первого запуска: только если активных нет.
///
/// Проверка «у household нет действующих токенов» и выпуск идут в одной
/// транзакции под блокировкой строки household. Два одновременных POST шага
/// токена поэтому выпускают один токен: второй видит его и получает `None`
/// («шаг завершён»). CLI [`create_token`] это правило не использует — там
/// несколько токенов допустимы.
pub async fn create_wizard_token(
    pool: &PgPool,
    mode: TenancyMode,
    name: &str,
    scopes: &[String],
    now: DateTime<Utc>,
) -> Result<Option<IssuedToken>, DomainError> {
    let mut tx = pool.begin().await?;
    let household = match mode {
        TenancyMode::Single => {
            select_household(mode, households::list_active_for_update(&mut tx).await?)?
        }
        TenancyMode::Multi => return Err(DomainError::Validation("pass --household".into())),
    };

    let active =
        crate::storage::repositories::tokens::list_active(&mut tx, household.id, now).await?;
    if !active.is_empty() {
        tx.rollback().await?;
        return Ok(None);
    }

    let issued = tokens::issue(
        &mut tx,
        household.id,
        name,
        scopes,
        None,
        &admin_actor(),
        now,
    )
    .await?;
    tx.commit().await?;

    Ok(Some(issued))
}

/// Отозвать токен. Второй элемент — был ли токен отозван сейчас.
pub async fn revoke_token(
    pool: &PgPool,
    token_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(ApiToken, bool), DomainError> {
    let mut tx = pool.begin().await?;
    let result = tokens::revoke(&mut tx, token_id, &admin_actor(), now).await?;
    tx.commit().await?;

    Ok(result)
}

/// Отозвать токен household, сверив принадлежность в одной транзакции.
///
/// [`revoke_token`] household не проверяет, поэтому консоль перед отзывом
/// сверяет, что токен принадлежит household из пути: иначе на странице одного
/// дома можно было бы отозвать токен другого. Несуществующий или чужой токен —
/// `NotFound`; дальше отзыв идёт тем же путём, что у CLI (системный актор и
/// аудит `token_revoked`).
pub async fn revoke_household_token(
    pool: &PgPool,
    household_id: Uuid,
    token_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(ApiToken, bool), DomainError> {
    let mut tx = pool.begin().await?;
    let token = crate::storage::repositories::tokens::find_by_id(&mut tx, token_id)
        .await?
        .filter(|token| token.household_id == household_id)
        .ok_or(DomainError::NotFound)?;
    let result = tokens::revoke(&mut tx, token.id, &admin_actor(), now).await?;
    tx.commit().await?;

    Ok(result)
}

/// Токен household без секрета; чужой, несуществующий токен и мягко удалённый
/// household — `NotFound`.
pub async fn get_household_token(
    pool: &PgPool,
    mode: TenancyMode,
    household_id: Option<Uuid>,
    token_id: Uuid,
) -> Result<ApiToken, DomainError> {
    let mut conn = pool.acquire().await?;
    let household = resolve_household(&mut conn, mode, household_id).await?;
    crate::storage::repositories::tokens::find_by_id(&mut conn, token_id)
        .await?
        .filter(|token| token.household_id == household.id)
        .ok_or(DomainError::NotFound)
}

/// Токены household без секретов.
pub async fn list_tokens(
    pool: &PgPool,
    mode: TenancyMode,
    household_id: Option<Uuid>,
) -> Result<Vec<ApiToken>, DomainError> {
    let mut conn = pool.acquire().await?;
    let household = resolve_household(&mut conn, mode, household_id).await?;
    crate::storage::repositories::tokens::list(&mut conn, household.id).await
}

/// Создать household без владельца.
pub async fn create_household(
    pool: &PgPool,
    mode: TenancyMode,
    name: &str,
    timezone: &str,
    now: DateTime<Utc>,
) -> Result<Household, DomainError> {
    let mut tx = pool.begin().await?;
    let household =
        households::create_empty(&mut tx, mode, name, timezone, &admin_actor(), now).await?;
    tx.commit().await?;

    Ok(household)
}

/// Создать household вместе с владельцем одной транзакцией.
///
/// Telegram ID владельца уже занят другим активным пользователем — конфликт,
/// как у `admin user add`. Без имени используется [`DEFAULT_MEMBER_NAME`].
pub async fn create_household_with_owner(
    pool: &PgPool,
    mode: TenancyMode,
    name: &str,
    timezone: &str,
    telegram_user_id: i64,
    display_name: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(Household, User), DomainError> {
    require_positive_telegram_id(telegram_user_id)?;

    let owner = households::NewOwner {
        member: NewMember {
            telegram_user_id,
            // В приватном чате chat_id равен Telegram ID, как в `user add`.
            telegram_chat_id: telegram_user_id,
            display_name: display_name.unwrap_or(DEFAULT_MEMBER_NAME).to_owned(),
            username: None,
        },
        timezone: None,
    };

    let actor = admin_actor();
    let mut tx = pool.begin().await?;
    let (household, owner) = households::create_with_owner(
        &mut tx,
        mode,
        name,
        timezone,
        owner,
        households::Creator::Admin(&actor),
        now,
    )
    .await?;
    tx.commit().await?;

    Ok((household, owner))
}

/// Название активного household: нужно для подтверждения удаления.
pub async fn household_name(pool: &PgPool, household_id: Uuid) -> Result<String, DomainError> {
    let mut conn = pool.acquire().await?;
    Ok(households::get(&mut conn, household_id).await?.name)
}

/// Активные участники активного household.
///
/// Удалённый или несуществующий household — `NotFound`, как у
/// [`household_name`]: консоль не показывает участников дома, которого нет.
/// Состав читает репозиторий [`users::list_active`], своего SQL здесь нет.
pub async fn list_members(pool: &PgPool, household_id: Uuid) -> Result<Vec<User>, DomainError> {
    let mut conn = pool.acquire().await?;
    households::get(&mut conn, household_id).await?;
    users::list_active(&mut conn, household_id).await
}

/// Мягко удалить household от системного актора.
///
/// Уведомления участникам не отправляются: у CLI нет контекста бота, а при
/// починке инсталляции уведомлять некого.
pub async fn delete_household(
    pool: &PgPool,
    household_id: Uuid,
    now: DateTime<Utc>,
) -> Result<members::DeletedHousehold, DomainError> {
    let mut tx = pool.begin().await?;
    let deleted =
        members::delete_household_unchecked(&mut tx, household_id, &admin_actor(), now).await?;
    tx.commit().await?;

    Ok(deleted)
}

/// Добавить участника. Без `household_id` используется единственный
/// существующий household в режиме `single`; в `multi` идентификатор обязателен.
pub async fn add_user(
    pool: &PgPool,
    mode: TenancyMode,
    household_id: Option<Uuid>,
    role: UserRole,
    telegram_user_id: i64,
    display_name: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(Household, User), DomainError> {
    require_positive_telegram_id(telegram_user_id)?;

    let mut tx = pool.begin().await?;
    let household = resolve_household(&mut tx, mode, household_id).await?;

    // В приватном чате chat_id равен Telegram ID, поэтому CLI достаточно ID.
    let user = users::add(
        &mut tx,
        household.id,
        role,
        NewMember {
            telegram_user_id,
            telegram_chat_id: telegram_user_id,
            display_name: display_name.unwrap_or(DEFAULT_MEMBER_NAME).to_owned(),
            username: None,
        },
        &admin_actor(),
        now,
    )
    .await?;
    tx.commit().await?;

    Ok((household, user))
}

/// Сводка household для `admin household list`.
#[derive(Debug, Clone, Serialize)]
pub struct HouseholdSummary {
    /// Идентификатор.
    pub id: Uuid,
    /// Название.
    pub name: String,
    /// Часовой пояс IANA.
    pub timezone: String,
    /// Telegram ID активного владельца.
    pub owner_telegram_id: Option<i64>,
    /// Число активных участников.
    pub members: i64,
    /// Число открытых задач.
    pub open_tasks: i64,
    /// Число активных (не отозванных и не истёкших) токенов.
    pub active_tokens: i64,
    /// Время создания.
    pub created_at: DateTime<Utc>,
}

/// Все неудалённые household с агрегатами одним запросом.
///
/// Открытая задача — та же, что в [`items::stats`]: неудалённая, в
/// неудалённом неархивном списке `tasks` со статусом `open`. Активный токен
/// не отозван и не истёк на момент `now`.
pub async fn list_households(
    pool: &PgPool,
    now: DateTime<Utc>,
) -> Result<Vec<HouseholdSummary>, DomainError> {
    household_summaries(pool, now, None).await
}

/// Сводка одного активного household; удалённый или неизвестный — `None`.
pub async fn household_summary(
    pool: &PgPool,
    household_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<HouseholdSummary>, DomainError> {
    Ok(household_summaries(pool, now, Some(household_id))
        .await?
        .into_iter()
        .next())
}

/// Общий запрос сводок: без `household_id` — все активные household.
async fn household_summaries(
    pool: &PgPool,
    now: DateTime<Utc>,
    household_id: Option<Uuid>,
) -> Result<Vec<HouseholdSummary>, DomainError> {
    let rows = sqlx::query_as::<_, HouseholdSummaryRow>(
        "SELECT h.id, h.name, h.timezone, o.telegram_user_id AS owner_telegram_id,
                h.created_at,
                (SELECT count(*) FROM users u
                  WHERE u.household_id = h.id AND u.deleted_at IS NULL) AS members,
                (SELECT count(*) FROM items i
                   JOIN lists l ON l.id = i.list_id
                  WHERE i.household_id = h.id
                    AND i.deleted_at IS NULL
                    AND l.deleted_at IS NULL
                    AND NOT l.is_archived
                    AND l.kind = 'tasks'
                    AND i.status = 'open') AS open_tasks,
                (SELECT count(*) FROM api_tokens t
                  WHERE t.household_id = h.id
                    AND t.revoked_at IS NULL
                    AND (t.expires_at IS NULL OR t.expires_at > $1)) AS active_tokens
         FROM households h
         LEFT JOIN users o
                ON o.household_id = h.id
               AND o.role = 'owner'
               AND o.deleted_at IS NULL
         WHERE h.deleted_at IS NULL
           AND ($2::uuid IS NULL OR h.id = $2)
         ORDER BY h.created_at, h.id",
    )
    .bind(now)
    .bind(household_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| HouseholdSummary {
            id: row.id,
            name: row.name,
            timezone: row.timezone,
            owner_telegram_id: row.owner_telegram_id,
            members: row.members,
            open_tasks: row.open_tasks,
            active_tokens: row.active_tokens,
            created_at: row.created_at,
        })
        .collect())
}

/// Активный household, выбранный правилом [`select_household`].
///
/// `None` — правило не выбрало один household (ноль, несколько или `multi`):
/// консоль показывает список, а не ошибку.
pub async fn selected_household(
    pool: &PgPool,
    mode: TenancyMode,
) -> Result<Option<Household>, DomainError> {
    let mut conn = pool.acquire().await?;
    let active = households::list_active(&mut conn).await?;
    Ok(select_household(mode, active).ok())
}

#[derive(sqlx::FromRow)]
struct HouseholdSummaryRow {
    id: Uuid,
    name: String,
    timezone: String,
    owner_telegram_id: Option<i64>,
    created_at: DateTime<Utc>,
    members: i64,
    open_tasks: i64,
    active_tokens: i64,
}

/// Количество заданий каждой очереди по статусам.
///
/// Содержимое сообщений и payload не читается: только `status` и `count`.
#[derive(Debug, Clone, Default)]
pub struct QueueStats {
    /// `telegram_updates` по статусам.
    pub telegram_updates: Vec<(String, i64)>,
    /// `outbox` по статусам.
    pub outbox: Vec<(String, i64)>,
    /// `capture_jobs` по статусам.
    pub capture_jobs: Vec<(String, i64)>,
    /// `notification_deliveries` по статусам.
    pub notification_deliveries: Vec<(String, i64)>,
    /// Время самого старого готового обновления.
    pub oldest_ready: Option<DateTime<Utc>>,
    /// Момент расчёта; нужен для возраста oldest_ready.
    pub now: DateTime<Utc>,
}

/// Собрать статистику очередей.
pub async fn queue_stats(pool: &PgPool, now: DateTime<Utc>) -> Result<QueueStats, DomainError> {
    let mut conn = pool.acquire().await?;

    let telegram_updates = status_counts(&mut conn, "telegram_updates").await?;
    let outbox = status_counts(&mut conn, "outbox").await?;
    let capture_jobs = status_counts(&mut conn, "capture_jobs").await?;
    let notification_deliveries = status_counts(&mut conn, "notification_deliveries").await?;
    let oldest_ready = queue::oldest_ready(&mut conn, now).await?;

    Ok(QueueStats {
        telegram_updates,
        outbox,
        capture_jobs,
        notification_deliveries,
        oldest_ready,
        now,
    })
}

/// Счётчики по статусам одной таблицы. Имя таблицы задаётся только
/// константой в этом модуле.
async fn status_counts(
    conn: &mut PgConnection,
    table: &'static str,
) -> Result<Vec<(String, i64)>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT status::text, count(*)::bigint
         FROM {table}
         GROUP BY status
         ORDER BY status"
    ))
    .fetch_all(conn)
    .await
}

/// Выгрузка household: список, задачи, участники и их настройки.
///
/// Хеши токенов, callback-токены, outbox, очереди и `llm_runs` не читаются.
#[derive(Debug, Serialize)]
pub struct Export {
    /// Момент формирования выгрузки.
    pub exported_at: DateTime<Utc>,
    /// Household.
    pub household: ExportHousehold,
    /// Активные участники.
    pub members: Vec<ExportMember>,
    /// Неудалённые списки, включая архивные.
    pub lists: Vec<ExportList>,
    /// Неудалённые задачи, включая выполненные.
    pub items: Vec<ExportItem>,
    /// Сохранённые виды household (семейные и личные активных участников).
    pub saved_views: Vec<ExportSavedView>,
    /// Отделы покупок household.
    pub shopping_categories: Vec<ExportShoppingCategory>,
    /// Магазины household с индивидуальным порядком отделов.
    pub shopping_stores: Vec<ExportShoppingStore>,
    /// Память автокатегоризации покупок household.
    pub shopping_category_memory: Vec<ExportCategoryMemory>,
}

/// Отдел покупок в выгрузке.
#[derive(Debug, Serialize)]
pub struct ExportShoppingCategory {
    /// Идентификатор.
    pub id: Uuid,
    /// Название отдела.
    pub name: String,
    /// Порядковый номер отдела.
    pub position: i32,
    /// Время создания.
    pub created_at: DateTime<Utc>,
    /// Время изменения.
    pub updated_at: DateTime<Utc>,
}

/// Магазин в выгрузке с порядком отделов.
#[derive(Debug, Serialize)]
pub struct ExportShoppingStore {
    /// Идентификатор.
    pub id: Uuid,
    /// Название магазина.
    pub name: String,
    /// Настроенные отделы в порядке обхода.
    pub category_ids: Vec<Uuid>,
    /// Время создания.
    pub created_at: DateTime<Utc>,
    /// Время изменения.
    pub updated_at: DateTime<Utc>,
}

/// Запись памяти автокатегоризации в выгрузке.
#[derive(Debug, Serialize)]
pub struct ExportCategoryMemory {
    /// Нормализованное название позиции.
    pub normalized_title: String,
    /// Запомненный отдел.
    pub category_id: Uuid,
    /// Время последнего обновления записи.
    pub updated_at: DateTime<Utc>,
}

/// Сохранённый вид в выгрузке.
#[derive(Debug, Serialize)]
pub struct ExportSavedView {
    /// Идентификатор.
    pub id: Uuid,
    /// Область видимости.
    pub scope: SavedViewScope,
    /// Владелец личного вида (`None` для семейного).
    pub owner_user_id: Option<Uuid>,
    /// Название.
    pub name: String,
    /// Спецификация фильтра.
    pub filter: FilterSpec,
    /// Время создания.
    pub created_at: DateTime<Utc>,
    /// Время изменения.
    pub updated_at: DateTime<Utc>,
}

/// Household в выгрузке.
#[derive(Debug, Serialize)]
pub struct ExportHousehold {
    /// Идентификатор.
    pub id: Uuid,
    /// Название.
    pub name: String,
    /// Часовой пояс IANA.
    pub timezone: String,
    /// Время создания.
    pub created_at: DateTime<Utc>,
    /// Настройки household. В схеме отдельной таблицы нет, поэтому поле
    /// остаётся пустым объектом; настройки уведомлений — у участников.
    pub settings: serde_json::Value,
}

/// Участник в выгрузке: без Telegram chat state.
#[derive(Debug, Serialize)]
pub struct ExportMember {
    /// Идентификатор.
    pub id: Uuid,
    /// Отображаемое имя.
    pub display_name: String,
    /// Telegram username, если известен.
    pub username: Option<String>,
    /// Роль.
    pub role: UserRole,
    /// Личный часовой пояс.
    pub timezone: Option<String>,
    /// Настройки участника.
    pub settings: serde_json::Value,
    /// Время создания.
    pub created_at: DateTime<Utc>,
}

/// Список в выгрузке.
#[derive(Debug, Serialize)]
pub struct ExportList {
    /// Идентификатор.
    pub id: Uuid,
    /// Тип.
    pub kind: ListKind,
    /// Название.
    pub name: String,
    /// Список по умолчанию.
    pub is_default: bool,
    /// Архивирован.
    pub is_archived: bool,
    /// Позиция.
    pub position: i32,
    /// Время создания.
    pub created_at: DateTime<Utc>,
    /// Время изменения.
    pub updated_at: DateTime<Utc>,
}

/// Задача в выгрузке: все поля `items` плюс напоминания.
#[derive(Debug, Serialize)]
pub struct ExportItem {
    /// Поля элемента.
    #[serde(flatten)]
    pub item: Item,
    /// Записи напоминаний по этому элементу.
    pub reminders: Vec<Reminder>,
}

/// Напоминание, связанное с задачей.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Reminder {
    /// Тип уведомления.
    pub kind: String,
    /// Ключ вхождения.
    pub occurrence_key: String,
    /// Статус доставки.
    pub status: String,
    /// Время, начиная с которого напоминание можно доставлять.
    pub scheduled_at: DateTime<Utc>,
    /// Запись перенесена тихими часами.
    pub deferred: bool,
}

#[derive(sqlx::FromRow)]
struct ReminderRow {
    item_id: Uuid,
    kind: String,
    occurrence_key: String,
    status: String,
    scheduled_at: DateTime<Utc>,
    deferred: bool,
}

/// Сформировать выгрузку household.
///
/// Все чтения идут в одной транзакции `REPEATABLE READ READ ONLY`: участники,
/// списки, задачи и напоминания видны на один момент, а случайная запись из
/// выгрузки невозможна.
///
/// Мягко удалённые участники, списки и задачи не включаются.
///
/// После чтения пишется событие `household_exported` от системного актора:
/// его получают и CLI, и консоль, потому что функция общая.
pub async fn export(
    pool: &PgPool,
    mode: TenancyMode,
    household_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<Export, DomainError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let household = resolve_household(&mut tx, mode, household_id).await?;
    let members = users::list_active(&mut tx, household.id).await?;
    let lists = lists::list(&mut tx, household.id).await?;
    let items = items::all_for_export(&mut tx, household.id).await?;
    let reminders = reminders_for(&mut tx, household.id).await?;
    let saved_views = saved_views::list_for_export(&mut tx, household.id).await?;
    let shopping_categories = shopping::list_categories(&mut tx, household.id).await?;
    let shopping_stores = shopping::list_stores(&mut tx, household.id).await?;
    let shopping_category_memory = shopping::list_memory(&mut tx, household.id).await?;
    tx.commit().await?;

    // Событие — отдельная короткая запись после снимка. Payload пуст: ни
    // участников, ни списков, ни задач в журнале нет, только household.
    // Сбой записи возвращает ошибку: выгрузка без аудита не отдаётся.
    let mut conn = pool.acquire().await?;
    audit::record(
        &mut conn,
        Some(household.id),
        &admin_actor(),
        AuditEventType::HouseholdExported,
        serde_json::json!({}),
        now,
    )
    .await?;

    let mut by_item: HashMap<Uuid, Vec<Reminder>> = HashMap::new();
    for row in reminders {
        by_item.entry(row.item_id).or_default().push(Reminder {
            kind: row.kind,
            occurrence_key: row.occurrence_key,
            status: row.status,
            scheduled_at: row.scheduled_at,
            deferred: row.deferred,
        });
    }

    Ok(Export {
        exported_at: now,
        household: ExportHousehold {
            id: household.id,
            name: household.name,
            timezone: household.timezone,
            created_at: household.created_at,
            settings: serde_json::Value::Object(serde_json::Map::new()),
        },
        members: members
            .into_iter()
            .map(|user| ExportMember {
                id: user.id,
                display_name: user.display_name,
                username: user.username,
                role: user.role,
                timezone: user.timezone,
                settings: user.settings,
                created_at: user.created_at,
            })
            .collect(),
        lists: lists
            .into_iter()
            .map(|list| ExportList {
                id: list.id,
                kind: list.kind,
                name: list.name,
                is_default: list.is_default,
                is_archived: list.is_archived,
                position: list.position,
                created_at: list.created_at,
                updated_at: list.updated_at,
            })
            .collect(),
        items: items
            .into_iter()
            .map(|item| ExportItem {
                reminders: by_item.remove(&item.id).unwrap_or_default(),
                item,
            })
            .collect(),
        saved_views: saved_views
            .into_iter()
            .map(|view| ExportSavedView {
                id: view.id,
                scope: view.scope,
                owner_user_id: view.owner_user_id,
                name: view.name,
                filter: view.filter,
                created_at: view.created_at,
                updated_at: view.updated_at,
            })
            .collect(),
        shopping_categories: shopping_categories
            .into_iter()
            .map(|category| ExportShoppingCategory {
                id: category.id,
                name: category.name,
                position: category.position,
                created_at: category.created_at,
                updated_at: category.updated_at,
            })
            .collect(),
        shopping_stores: shopping_stores
            .into_iter()
            .map(|store| ExportShoppingStore {
                id: store.id,
                name: store.name,
                category_ids: store.category_ids,
                created_at: store.created_at,
                updated_at: store.updated_at,
            })
            .collect(),
        shopping_category_memory: shopping_category_memory
            .into_iter()
            .map(|entry| ExportCategoryMemory {
                normalized_title: entry.normalized_title,
                category_id: entry.category_id,
                updated_at: entry.updated_at,
            })
            .collect(),
    })
}

async fn reminders_for(
    conn: &mut PgConnection,
    household_id: Uuid,
) -> Result<Vec<ReminderRow>, DomainError> {
    let rows = sqlx::query_as::<_, ReminderRow>(
        "SELECT item_id, kind::text AS kind, occurrence_key,
                status::text AS status, scheduled_at, deferred
         FROM notification_deliveries
         WHERE household_id = $1 AND item_id IS NOT NULL
         ORDER BY scheduled_at, id",
    )
    .bind(household_id)
    .fetch_all(conn)
    .await?;
    Ok(rows)
}

/// Household из аргумента или, если его не указали, единственный существующий
/// в режиме `single`. В `multi` аргумент обязателен.
pub async fn resolve_household(
    conn: &mut sqlx::PgConnection,
    mode: TenancyMode,
    household_id: Option<Uuid>,
) -> Result<Household, DomainError> {
    match household_id {
        Some(id) => households::get(conn, id).await,
        None => select_household(mode, households::list_active(conn).await?),
    }
}

/// Выбрать household, когда администратор его не указал.
///
/// В `single` допустим только единственный household; в `multi` без явного
/// идентификатора команда всегда завершается ошибкой.
pub fn select_household(
    mode: TenancyMode,
    mut all: Vec<Household>,
) -> Result<Household, DomainError> {
    match mode {
        TenancyMode::Multi => Err(DomainError::Validation("pass --household".into())),
        TenancyMode::Single => match all.len() {
            0 => Err(DomainError::Validation(
                "no household exists; create one with `admin household create`".into(),
            )),
            1 => Ok(all.remove(0)),
            count => Err(DomainError::Validation(format!(
                "{count} households exist; pass --household"
            ))),
        },
    }
}

/// Человекочитаемое описание ошибки для CLI с HTTP-подобным кодом.
pub fn describe(error: &DomainError) -> String {
    match error {
        DomainError::Validation(message) => format!("invalid input (422): {message}"),
        DomainError::NotFound => "not found (404)".into(),
        DomainError::Forbidden(message) => format!("forbidden (403): {message}"),
        DomainError::Conflict { message, .. } => format!("conflict (409): {message}"),
        DomainError::Database(error) => format!("database error: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn household(name: &str) -> Household {
        Household {
            id: Uuid::now_v7(),
            name: name.into(),
            timezone: "Europe/Moscow".into(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            deleted_at: None,
        }
    }

    #[test]
    fn implicit_household_must_be_unique_in_single_mode() {
        assert!(select_household(TenancyMode::Single, Vec::new()).is_err());
        let single = household("A");
        assert_eq!(
            select_household(TenancyMode::Single, vec![single.clone()])
                .expect("single")
                .id,
            single.id
        );
        assert!(
            select_household(TenancyMode::Single, vec![household("A"), household("B")]).is_err()
        );
    }

    #[test]
    fn multi_mode_requires_an_explicit_household_even_when_unique() {
        for all in [
            Vec::new(),
            vec![household("A")],
            vec![household("A"), household("B")],
        ] {
            let error = select_household(TenancyMode::Multi, all).expect_err("multi needs an id");
            assert!(
                matches!(error, DomainError::Validation(ref message) if message.contains("--household")),
                "the error must ask for --household: {error:?}"
            );
        }
    }

    #[test]
    fn errors_carry_http_like_codes() {
        assert!(describe(&DomainError::conflict("x")).contains("409"));
        assert!(describe(&DomainError::NotFound).contains("404"));
    }
}
