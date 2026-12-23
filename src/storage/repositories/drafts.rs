//! Репозиторий черновиков capture.
//!
//! Таблица хранит и неподтверждённые черновики, и применённые capture:
//! `items.capture_id` ссылается на строку, пока её не удалит retention.

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use sqlx::{FromRow, PgConnection};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::models::{CaptureMode, CaptureSource, DraftStatus};

/// Время жизни неподтверждённого черновика.
pub const DRAFT_TTL_MINUTES: i64 = 15;

const COLUMNS: &str = "id, household_id, user_id, chat_id, source, mode, idempotency_key, \
    request_hash, raw_text, raw_parts, parsed, status, fallback, prompt_version, \
    telegram_message_id, created_at, expires_at, applied_at";

/// Строка `capture_drafts`.
#[derive(Debug, Clone, FromRow)]
pub struct Draft {
    /// Идентификатор; совпадает с `capture_id` внешнего capture.
    pub id: Uuid,
    /// Household.
    pub household_id: Uuid,
    /// Автор; у голосового capture его нет.
    pub user_id: Option<Uuid>,
    /// Чат Telegram.
    pub chat_id: Option<i64>,
    /// Источник.
    pub source: CaptureSource,
    /// Режим.
    pub mode: CaptureMode,
    /// Ключ идемпотентности.
    pub idempotency_key: Option<String>,
    /// Хеш тела запроса для сравнения повторов.
    pub request_hash: Option<String>,
    /// Исходный текст: склейка частей через перевод строки.
    pub raw_text: String,
    /// Части исходного текста по порядку отправки.
    pub raw_parts: Vec<String>,
    /// Структура черновика.
    pub parsed: Option<Value>,
    /// Статус.
    pub status: DraftStatus,
    /// Черновик собран без LLM.
    pub fallback: bool,
    /// Версия промпта.
    pub prompt_version: Option<String>,
    /// Сообщение с карточкой.
    pub telegram_message_id: Option<i64>,
    /// Момент создания.
    pub created_at: DateTime<Utc>,
    /// Момент истечения.
    pub expires_at: DateTime<Utc>,
    /// Момент применения.
    pub applied_at: Option<DateTime<Utc>>,
}

impl Draft {
    /// Срок жизни вышел к моменту `now`.
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at <= now
    }
}

/// Данные нового черновика.
#[derive(Debug, Clone)]
pub struct NewDraft {
    /// Идентификатор.
    pub id: Uuid,
    /// Household.
    pub household_id: Uuid,
    /// Автор.
    pub user_id: Option<Uuid>,
    /// Чат Telegram.
    pub chat_id: Option<i64>,
    /// Источник.
    pub source: CaptureSource,
    /// Режим.
    pub mode: CaptureMode,
    /// Ключ идемпотентности.
    pub idempotency_key: Option<String>,
    /// Хеш тела запроса.
    pub request_hash: Option<String>,
    /// Исходный текст, уже очищенный от управляющих символов.
    pub raw_text: String,
    /// Части исходного текста, уже очищенные от управляющих символов.
    pub raw_parts: Vec<String>,
    /// Структура черновика.
    pub parsed: Value,
    /// Черновик собран без LLM.
    pub fallback: bool,
    /// Версия промпта.
    pub prompt_version: Option<String>,
}

/// Создать черновик со сроком жизни [`DRAFT_TTL_MINUTES`].
pub async fn insert(
    conn: &mut PgConnection,
    draft: NewDraft,
    now: DateTime<Utc>,
) -> Result<Draft, DomainError> {
    insert_with_status(conn, draft, DraftStatus::Pending, now).await
}

/// Создать уже применённый capture: строка сразу в статусе `applied`.
///
/// Нужен внешнему `auto`, где элементы, события и сама строка пишутся одной
/// транзакцией и промежуточного `pending`-состояния нет.
pub async fn insert_applied(
    conn: &mut PgConnection,
    draft: NewDraft,
    now: DateTime<Utc>,
) -> Result<Draft, DomainError> {
    insert_with_status(conn, draft, DraftStatus::Applied, now).await
}

async fn insert_with_status(
    conn: &mut PgConnection,
    draft: NewDraft,
    status: DraftStatus,
    now: DateTime<Utc>,
) -> Result<Draft, DomainError> {
    let applied_at = (status == DraftStatus::Applied).then_some(now);
    let row = sqlx::query_as::<_, Draft>(&format!(
        "INSERT INTO capture_drafts (
             id, household_id, user_id, chat_id, source, mode, idempotency_key,
             request_hash, raw_text, raw_parts, parsed, status, fallback, prompt_version,
             created_at, expires_at, applied_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
         RETURNING {COLUMNS}"
    ))
    .bind(draft.id)
    .bind(draft.household_id)
    .bind(draft.user_id)
    .bind(draft.chat_id)
    .bind(draft.source)
    .bind(draft.mode)
    .bind(draft.idempotency_key)
    .bind(draft.request_hash)
    .bind(draft.raw_text)
    .bind(draft.raw_parts)
    .bind(draft.parsed)
    .bind(status)
    .bind(draft.fallback)
    .bind(draft.prompt_version)
    .bind(now)
    .bind(now + Duration::minutes(DRAFT_TTL_MINUTES))
    .bind(applied_at)
    .fetch_one(conn)
    .await?;

    Ok(row)
}

/// Получить черновик household; чужой или несуществующий — `NotFound`.
pub async fn get(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
) -> Result<Draft, DomainError> {
    fetch(conn, household_id, draft_id, false).await
}

/// Получить черновик, заблокировав строку до конца транзакции: параллельные
/// подтверждения и правки выстраиваются в очередь.
pub async fn get_for_update(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
) -> Result<Draft, DomainError> {
    fetch(conn, household_id, draft_id, true).await
}

async fn fetch(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    lock: bool,
) -> Result<Draft, DomainError> {
    let suffix = if lock { " FOR UPDATE" } else { "" };
    sqlx::query_as::<_, Draft>(&format!(
        "SELECT {COLUMNS} FROM capture_drafts
         WHERE id = $1 AND household_id = $2{suffix}"
    ))
    .bind(draft_id)
    .bind(household_id)
    .fetch_optional(conn)
    .await?
    .ok_or(DomainError::NotFound)
}

/// Класс advisory-блокировки черновиков Telegram в двухкомпонентном
/// пространстве ключей.
///
/// Свой класс не пересекается ни с однокомпонентными ключами
/// (`lock_telegram_user`, доставка), ни с классом создания household; объект —
/// хеш чата.
const DRAFT_LOCK_CLASS: i32 = 0x4452_4146; // "DRAF"

/// Сериализовать выбор и создание ожидающего черновика одного чата.
///
/// Блокировка транзакционная: без неё два одновременно завершившихся разбора
/// не видят незакоммиченный черновик друг друга и создают два новых.
pub async fn lock_chat(conn: &mut PgConnection, chat_id: i64) -> Result<(), DomainError> {
    let object = (chat_id ^ (chat_id >> 32)) as i32;
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(DRAFT_LOCK_CLASS)
        .bind(object)
        .execute(conn)
        .await?;
    Ok(())
}

/// Последний ожидающий черновик Telegram этого чата и пользователя под
/// `FOR UPDATE`.
///
/// Истёкший по `expires_at`, но ещё `pending` черновик ожидающим не считается.
pub async fn pending_telegram_for_update(
    conn: &mut PgConnection,
    household_id: Uuid,
    chat_id: i64,
    user_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<Option<Draft>, DomainError> {
    let row = sqlx::query_as::<_, Draft>(&format!(
        "SELECT {COLUMNS} FROM capture_drafts
         WHERE household_id = $1 AND chat_id = $2
           AND user_id IS NOT DISTINCT FROM $3
           AND source = 'telegram' AND status = 'pending' AND expires_at > $4
         ORDER BY created_at DESC, id DESC
         LIMIT 1
         FOR UPDATE"
    ))
    .bind(household_id)
    .bind(chat_id)
    .bind(user_id)
    .bind(now)
    .fetch_optional(conn)
    .await?;
    Ok(row)
}

/// Ожидающий черновик Telegram для возврата из главного меню.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingTelegram {
    /// Черновик.
    pub draft_id: Uuid,
    /// Сколько пунктов в нём осталось.
    pub items: i64,
}

/// Самый свежий ожидающий черновик Telegram этого чата и пользователя.
///
/// Читается при каждой отрисовке меню, поэтому истёкший черновик строку не
/// показывает. Блокировка строки здесь не нужна: меню только читает.
pub async fn latest_pending_telegram(
    conn: &mut PgConnection,
    household_id: Uuid,
    chat_id: i64,
    user_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<Option<PendingTelegram>, DomainError> {
    let row = sqlx::query_as::<_, (Uuid, i64)>(
        "SELECT id,
                CASE WHEN jsonb_typeof(parsed->'items') = 'array'
                     THEN jsonb_array_length(parsed->'items')
                     ELSE 0
                END::bigint
         FROM capture_drafts
         WHERE household_id = $1 AND chat_id = $2
           AND user_id IS NOT DISTINCT FROM $3
           AND source = 'telegram' AND status = 'pending' AND expires_at > $4
         ORDER BY created_at DESC, id DESC
         LIMIT 1",
    )
    .bind(household_id)
    .bind(chat_id)
    .bind(user_id)
    .bind(now)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|(draft_id, items)| PendingTelegram { draft_id, items }))
}

/// Заменить содержимое ожидающего черновика после дописывания разбора.
pub async fn append(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    parsed: &Value,
    raw_text: &str,
    raw_parts: &[String],
    expires_at: DateTime<Utc>,
) -> Result<(), DomainError> {
    sqlx::query(
        "UPDATE capture_drafts
         SET parsed = $3, raw_text = $4, raw_parts = $5, expires_at = $6
         WHERE id = $1 AND household_id = $2 AND status = 'pending'",
    )
    .bind(draft_id)
    .bind(household_id)
    .bind(parsed)
    .bind(raw_text)
    .bind(raw_parts)
    .bind(expires_at)
    .execute(conn)
    .await?;
    Ok(())
}

/// Заменить структуру ожидающего черновика.
pub async fn set_parsed(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    parsed: &Value,
) -> Result<(), DomainError> {
    sqlx::query(
        "UPDATE capture_drafts SET parsed = $3
         WHERE id = $1 AND household_id = $2 AND status = 'pending'",
    )
    .bind(draft_id)
    .bind(household_id)
    .bind(parsed)
    .execute(conn)
    .await?;
    Ok(())
}

/// Перевести ожидающий черновик в конечный статус. Применённый черновик
/// получает `applied_at`.
pub async fn finish(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    status: DraftStatus,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let applied_at = (status == DraftStatus::Applied).then_some(now);
    sqlx::query(
        "UPDATE capture_drafts SET status = $3, applied_at = $4
         WHERE id = $1 AND household_id = $2 AND status = 'pending'",
    )
    .bind(draft_id)
    .bind(household_id)
    .bind(status)
    .bind(applied_at)
    .execute(conn)
    .await?;
    Ok(())
}

/// Запомнить сообщение с карточкой черновика.
pub async fn set_message(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    message_id: i64,
) -> Result<(), DomainError> {
    sqlx::query(
        "UPDATE capture_drafts SET telegram_message_id = $3
         WHERE id = $1 AND household_id = $2",
    )
    .bind(draft_id)
    .bind(household_id)
    .bind(message_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Привязать созданные элементы к capture.
pub async fn link_items(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    item_ids: &[Uuid],
) -> Result<(), DomainError> {
    sqlx::query(
        "UPDATE items SET capture_id = $3
         WHERE household_id = $1 AND id = ANY($2)",
    )
    .bind(household_id)
    .bind(item_ids)
    .bind(draft_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Последний применённый голосовой capture household не старше `since`,
/// опционально ограниченный автором `author_user_id`.
///
/// Запрос опирается на `capture_source_applied_idx (household_id, source,
/// applied_at DESC)`. Уже отменённый capture остаётся `applied`, поэтому
/// повторный `undo-last` найдёт его же, а не более ранний.
pub async fn last_voice_applied(
    conn: &mut PgConnection,
    household_id: Uuid,
    since: DateTime<Utc>,
    author_user_id: Option<Uuid>,
) -> Result<Option<Draft>, DomainError> {
    let row = sqlx::query_as::<_, Draft>(&format!(
        "SELECT {COLUMNS} FROM capture_drafts
         WHERE household_id = $1 AND source = 'ha_voice' AND status = 'applied'
           AND applied_at >= $2
           AND ($3::uuid IS NULL OR user_id = $3)
         ORDER BY applied_at DESC, id DESC
         LIMIT 1"
    ))
    .bind(household_id)
    .bind(since)
    .bind(author_user_id)
    .fetch_optional(conn)
    .await?;
    Ok(row)
}

/// Идентификаторы элементов capture в порядке создания, включая удалённые.
pub async fn linked_item_ids(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
) -> Result<Vec<Uuid>, DomainError> {
    let ids = sqlx::query_scalar(
        "SELECT id FROM items
         WHERE household_id = $1 AND capture_id = $2
         ORDER BY created_at, id",
    )
    .bind(household_id)
    .bind(draft_id)
    .fetch_all(conn)
    .await?;
    Ok(ids)
}
