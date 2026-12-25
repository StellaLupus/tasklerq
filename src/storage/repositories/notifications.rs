//! Записи доставки уведомлений.
//!
//! Тип уведомления — Rust-enum с `sqlx::Type`: опечатка в имени PostgreSQL-типа
//! ловится компилятором, а не SQL-сервером. Уведомление о назначении ставится
//! в той же транзакции, что и смена исполнителя, поэтому доставка не зависит
//! от выбора `EventType` и не теряется при обновлении, меняющем несколько
//! полей сразу.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{FromRow, PgConnection};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::models::{Actor, ItemStatus, ListKind};

/// Тип уведомления; совпадает с PostgreSQL-типом `notification_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "notification_kind", rename_all = "lowercase")]
pub enum NotificationKind {
    /// Напоминание о сроке.
    Reminder,
    /// Утренняя сводка.
    Digest,
    /// Назначение исполнителя.
    Assignment,
    /// Отложенное напоминание; ключ включает время snooze.
    Snooze,
}

impl NotificationKind {
    /// Значение типа для подписей и ключей.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reminder => "reminder",
            Self::Digest => "digest",
            Self::Assignment => "assignment",
            Self::Snooze => "snooze",
        }
    }
}

/// Ключ snooze-доставки: время, на которое пользователь отложил напоминание.
pub fn snooze_key(deliver_at: DateTime<Utc>) -> String {
    format!("snooze:{}", deliver_at.timestamp())
}

/// Итог действия над блоком сводного сообщения.
///
/// Хранится в `notification_deliveries.batch_state`; строка без состояния —
/// блок ещё открыт. Значение `changed` намеренно отсутствует: задача,
/// изменившаяся после выпуска, перерисовывается по текущему состоянию, а не
/// замирает без кнопок.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub enum BatchState {
    /// Задача завершена действием из сводного сообщения.
    Done,
    /// Задача отложена действием из сводного сообщения.
    Snoozed,
    /// Задача удалена или недоступна.
    Missing,
}

/// Время из ключа snooze-доставки.
pub fn snooze_key_time(key: &str) -> Option<DateTime<Utc>> {
    let seconds = key.strip_prefix("snooze:")?.parse::<i64>().ok()?;
    DateTime::from_timestamp(seconds, 0)
}

/// Новая запись доставки.
pub struct NewDelivery<'a> {
    /// Household получателя.
    pub household_id: Uuid,
    /// Получатель.
    pub user_id: Uuid,
    /// Элемент; пусто у сводки.
    pub item_id: Option<Uuid>,
    /// Тип уведомления.
    pub kind: NotificationKind,
    /// Ключ вхождения: срок, дата сводки или id события назначения.
    pub occurrence_key: &'a str,
    /// Вхождение срока, из которого отложено snooze; у остальных видов пусто.
    pub origin_key: Option<&'a str>,
    /// Сообщение «😴 Напомню …», которое заменит эта snooze-доставка;
    /// у остальных видов пусто.
    pub replaces_message_id: Option<i64>,
    /// Момент, начиная с которого запись можно доставлять.
    pub scheduled_at: DateTime<Utc>,
}

/// Вставить доставку, если такого актуального вхождения ещё нет.
///
/// `pending` и `sent` отфильтровываются в SQL, поэтому повторный тик не делает
/// лишних вставок. `cancelled` возвращается в `pending`, когда вхождение снова
/// стало актуальным (например, задачу завершили и сразу вернули).
pub async fn insert(
    conn: &mut PgConnection,
    delivery: &NewDelivery<'_>,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    Ok(insert_with_flags(conn, delivery, false, now).await?.0)
}

/// Вставить доставку сводки с опциональной привязкой к сохранённому виду
/// (`notification_deliveries.digest_view_id`).
pub async fn insert_digest(
    conn: &mut PgConnection,
    delivery: &NewDelivery<'_>,
    digest_view_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    let affected: Option<i64> = sqlx::query_scalar(
        "WITH upsert AS (
             INSERT INTO notification_deliveries (
                 id, household_id, user_id, item_id, occurrence_key, origin_key, kind,
                 status, scheduled_at, deferred, batched, replaces_message_id,
                 digest_view_id, created_at, updated_at
             )
             SELECT $1, $2, $3, $4, $5, $6, $7, 'pending', $8, false, false, $9,
                    $10, $11, $11
             WHERE NOT EXISTS (
                 SELECT 1 FROM notification_deliveries d
                 WHERE d.user_id = $3 AND d.item_id IS NOT DISTINCT FROM $4
                   AND d.occurrence_key = $5 AND d.kind = $7
                   AND d.origin_key IS NOT DISTINCT FROM $6
                   AND d.status IN ('pending', 'sent')
             )
             ON CONFLICT ON CONSTRAINT notification_deliveries_key_unique
             DO UPDATE SET
                 status = 'pending',
                 origin_key = EXCLUDED.origin_key,
                 scheduled_at = EXCLUDED.scheduled_at,
                 deferred = false,
                 batched = false,
                 replaces_message_id = EXCLUDED.replaces_message_id,
                 digest_view_id = EXCLUDED.digest_view_id,
                 outbox_seq = NULL,
                 updated_at = EXCLUDED.updated_at
             WHERE notification_deliveries.status = 'cancelled'
                OR (notification_deliveries.status = 'pending'
                    AND notification_deliveries.origin_key IS DISTINCT FROM EXCLUDED.origin_key)
             RETURNING 1
         )
         SELECT count(*) FROM upsert",
    )
    .bind(Uuid::now_v7())
    .bind(delivery.household_id)
    .bind(delivery.user_id)
    .bind(delivery.item_id)
    .bind(delivery.occurrence_key)
    .bind(delivery.origin_key)
    .bind(delivery.kind)
    .bind(delivery.scheduled_at)
    .bind(delivery.replaces_message_id)
    .bind(digest_view_id)
    .bind(now)
    .fetch_optional(conn)
    .await?;
    Ok(affected.unwrap_or(0) as u64)
}

/// Записать снимок строк сводки, её хеш и привязку к сохранённому виду
/// (`digest_view_id`) для доставки.
pub async fn set_digest_snapshot(
    conn: &mut PgConnection,
    delivery_id: Uuid,
    digest_items: &serde_json::Value,
    digest_hash: &str,
    digest_view_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE notification_deliveries
         SET digest_items = $2, digest_hash = $3, digest_view_id = $4, updated_at = $5
         WHERE id = $1",
    )
    .bind(delivery_id)
    .bind(digest_items)
    .bind(digest_hash)
    .bind(digest_view_id)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

/// Обновить `digest_view_id` доставки сводки.
pub async fn set_digest_view_id(
    conn: &mut PgConnection,
    delivery_id: Uuid,
    digest_view_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE notification_deliveries
         SET digest_view_id = $2, updated_at = $3
         WHERE id = $1",
    )
    .bind(delivery_id)
    .bind(digest_view_id)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

/// Прочитать `digest_view_id` доставки сводки.
pub async fn get_digest_view_id(
    conn: &mut PgConnection,
    delivery_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    let row: Option<Option<Uuid>> =
        sqlx::query_scalar("SELECT digest_view_id FROM notification_deliveries WHERE id = $1")
            .bind(delivery_id)
            .fetch_optional(conn)
            .await?;
    Ok(row.flatten())
}

/// Вставить snooze-доставку; возвращает затёртый id сообщения «😴 Напомню …».
///
/// Повторный snooze на то же время из другого сообщения при ожидающем snooze с
/// тем же ключом и `origin_key` записывает новое сообщение: `replaces_message_id`
/// строки обновляется, прежнее непустое значение возвращается как затёртое
/// (0017, решение 5). Строка блокируется обновлением, поэтому прежнее значение
/// читается атомарно с записью. Пустое новое значение (snooze из сводного
/// сообщения) ожидающую строку не трогает.
///
/// Если ветка `DO UPDATE` заменила непустой `replaces_message_id` другим
/// значением (snooze после отмены прежнего или со сменившимся `origin_key`),
/// прежнее сообщение эта доставка уже не заменит и его нужно удалить сразу.
/// Равное или пустое прежнее значение не возвращается. `batched` отмечает
/// групповой snooze («Отложить все на час»): такая доставка собирается в
/// сводное сообщение в свой срок, но не считается отложенной тихими часами —
/// ручной выпуск и баннер её не трогают.
pub async fn insert_snooze(
    conn: &mut PgConnection,
    delivery: &NewDelivery<'_>,
    batched: bool,
    now: DateTime<Utc>,
) -> Result<Option<i64>, sqlx::Error> {
    if delivery.replaces_message_id.is_some() {
        let previous: Option<(Option<i64>,)> = sqlx::query_as(
            "WITH previous AS (
                 SELECT id, replaces_message_id
                 FROM notification_deliveries
                 WHERE user_id = $1 AND item_id IS NOT DISTINCT FROM $2
                   AND occurrence_key = $3 AND kind = $4
                   AND origin_key IS NOT DISTINCT FROM $5
                   AND status = 'pending'
                   AND replaces_message_id IS DISTINCT FROM $6
                 FOR UPDATE
             )
             UPDATE notification_deliveries d
             SET replaces_message_id = $6, updated_at = $7
             FROM previous p
             WHERE d.id = p.id
             RETURNING p.replaces_message_id",
        )
        .bind(delivery.user_id)
        .bind(delivery.item_id)
        .bind(delivery.occurrence_key)
        .bind(delivery.kind)
        .bind(delivery.origin_key)
        .bind(delivery.replaces_message_id)
        .bind(now)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((overwritten,)) = previous {
            return Ok(overwritten);
        }
    }
    Ok(insert_with_flags(conn, delivery, batched, now).await?.1)
}

/// Вставить доставку; `batched` отмечает групповой snooze. Признак `deferred`
/// при вставке всегда снят: его выставляет только перенос тихими часами.
///
/// Возвращает число затронутых строк и затёртый `replaces_message_id` —
/// прежнее непустое значение, которое ветка `DO UPDATE` заменила другим.
/// Повторный snooze по тому же ключу и `origin_key` при ожидающей строке сюда
/// не доходит: его обрабатывает `insert_snooze` отдельным `UPDATE` с
/// блокировкой строки, где прежнее значение читается атомарно с записью.
/// Здесь остаются перезапись отменённой строки и смена `origin_key`. Для них
/// прежняя строка читается CTE `previous` того же запроса, но при
/// `READ COMMITTED` чтение и обновление не атомарны: CTE видит снимок на
/// начало запроса, а `ON CONFLICT DO UPDATE` обновляет актуальную версию
/// строки. Два одновременных snooze по одному ключу из разных сообщений
/// могут вернуть устаревший id. Гонка принята: для неё нужны два
/// одновременных нажатия по одной задаче на одно время.
async fn insert_with_flags(
    conn: &mut PgConnection,
    delivery: &NewDelivery<'_>,
    batched: bool,
    now: DateTime<Utc>,
) -> Result<(u64, Option<i64>), sqlx::Error> {
    let row: Option<(i64, Option<i64>)> = sqlx::query_as(
        "WITH previous AS (
             SELECT replaces_message_id
             FROM notification_deliveries
             WHERE user_id = $3 AND item_id IS NOT DISTINCT FROM $4
               AND occurrence_key = $5 AND kind = $7
         ),
         upsert AS (
             INSERT INTO notification_deliveries (
                 id, household_id, user_id, item_id, occurrence_key, origin_key, kind,
                 status, scheduled_at, deferred, batched, replaces_message_id,
                 created_at, updated_at
             )
             SELECT $1, $2, $3, $4, $5, $6, $7, 'pending', $8, false, $9, $10, $11, $11
             WHERE NOT EXISTS (
                 SELECT 1 FROM notification_deliveries d
                 WHERE d.user_id = $3 AND d.item_id IS NOT DISTINCT FROM $4
                   AND d.occurrence_key = $5 AND d.kind = $7
                   AND d.origin_key IS NOT DISTINCT FROM $6
                   AND d.status IN ('pending', 'sent')
             )
             ON CONFLICT ON CONSTRAINT notification_deliveries_key_unique
             DO UPDATE SET
                 status = 'pending',
                 origin_key = EXCLUDED.origin_key,
                 scheduled_at = EXCLUDED.scheduled_at,
                 deferred = EXCLUDED.deferred,
                 batched = EXCLUDED.batched,
                 replaces_message_id = EXCLUDED.replaces_message_id,
                 outbox_seq = NULL,
                 updated_at = EXCLUDED.updated_at
             WHERE notification_deliveries.status = 'cancelled'
                OR (notification_deliveries.status = 'pending'
                    AND notification_deliveries.origin_key IS DISTINCT FROM EXCLUDED.origin_key)
             RETURNING 1
         )
         SELECT count(*),
                max(previous.replaces_message_id)
                    FILTER (WHERE previous.replaces_message_id IS DISTINCT FROM $10)
         FROM upsert LEFT JOIN previous ON true",
    )
    .bind(Uuid::now_v7())
    .bind(delivery.household_id)
    .bind(delivery.user_id)
    .bind(delivery.item_id)
    .bind(delivery.occurrence_key)
    .bind(delivery.origin_key)
    .bind(delivery.kind)
    .bind(delivery.scheduled_at)
    .bind(batched)
    .bind(delivery.replaces_message_id)
    .bind(now)
    .fetch_optional(conn)
    .await?;
    Ok(match row {
        Some((affected, overwritten)) => (affected as u64, overwritten),
        None => (0, None),
    })
}

/// Сводное сообщение, выпущенное после тихих часов.
#[derive(Debug, Clone, FromRow)]
pub struct Batch {
    /// Идентификатор.
    pub id: Uuid,
    /// Household получателя.
    pub household_id: Uuid,
    /// Получатель.
    pub user_id: Uuid,
    /// Чат получателя.
    pub chat_id: i64,
    /// Текущая страница с нуля.
    pub page: i32,
    /// Сколько задач завершило «✓ Выполнить все».
    pub result_completed: Option<i32>,
    /// Сколько задач уже изменились к моменту «✓ Выполнить все».
    pub result_changed: Option<i32>,
}

/// Создать запись сводного сообщения.
pub async fn create_batch(
    conn: &mut PgConnection,
    id: Uuid,
    household_id: Uuid,
    user_id: Uuid,
    chat_id: i64,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO notification_batches
             (id, household_id, user_id, chat_id, page, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 0, $5, $5)",
    )
    .bind(id)
    .bind(household_id)
    .bind(user_id)
    .bind(chat_id)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

/// Получить сводное сообщение.
pub async fn get_batch(conn: &mut PgConnection, id: Uuid) -> Result<Option<Batch>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, household_id, user_id, chat_id, page, result_completed, result_changed
         FROM notification_batches WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await
}

/// Запомнить текущую страницу сводного сообщения.
pub async fn set_batch_page(
    conn: &mut PgConnection,
    id: Uuid,
    page: i32,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE notification_batches SET page = $2, updated_at = $3 WHERE id = $1")
        .bind(id)
        .bind(page)
        .bind(now)
        .execute(conn)
        .await?;
    Ok(())
}

/// Запомнить итог «✓ Выполнить все».
pub async fn set_batch_result(
    conn: &mut PgConnection,
    id: Uuid,
    completed: i32,
    changed: i32,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE notification_batches
         SET result_completed = $2, result_changed = $3, updated_at = $4
         WHERE id = $1",
    )
    .bind(id)
    .bind(completed)
    .bind(changed)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

/// Доставка, входящая в сводное сообщение, с текущим состоянием задачи.
#[derive(Debug, Clone, FromRow)]
pub struct BatchDelivery {
    /// Идентификатор доставки.
    pub id: Uuid,
    /// Элемент; у сводки пусто, у батча всегда есть.
    pub item_id: Option<Uuid>,
    /// Тип уведомления.
    pub kind: NotificationKind,
    /// Отложено тихими часами (не групповой snooze и не массовое назначение).
    pub deferred: bool,
    /// Версия задачи на момент выпуска.
    pub batch_version: Option<i32>,
    /// Итог действия над блоком.
    pub batch_state: Option<BatchState>,
    /// Время нового snooze.
    pub batch_snoozed_until: Option<DateTime<Utc>>,
    /// Snooze-доставка блока отменена.
    ///
    /// Отсутствие записи (retention мог удалить её как `sent`, так и
    /// `cancelled`, пока батч ещё жив) означает «не отменена»: блок остаётся
    /// отложенным.
    pub snooze_cancelled: bool,
    /// Момент выпуска.
    pub scheduled_at: DateTime<Utc>,
    /// Название задачи.
    pub title: Option<String>,
    /// Статус задачи.
    pub item_status: Option<ItemStatus>,
    /// Задача удалена.
    pub item_deleted_at: Option<DateTime<Utc>>,
    /// Текущая версия задачи.
    pub item_version: Option<i32>,
    /// Срок со временем.
    pub due_at: Option<DateTime<Utc>>,
    /// Срок на весь день.
    pub due_date: Option<NaiveDate>,
    /// Название списка.
    pub list_name: Option<String>,
    /// Вид списка: у события свои действия в блоке.
    pub list_kind: Option<ListKind>,
    /// Список удалён.
    pub list_deleted_at: Option<DateTime<Utc>>,
    /// Список в архиве.
    pub list_archived: Option<bool>,
}

/// Доставки сводного сообщения в порядке выпуска.
pub async fn batch_deliveries(
    conn: &mut PgConnection,
    batch_id: Uuid,
) -> Result<Vec<BatchDelivery>, sqlx::Error> {
    sqlx::query_as(
        "SELECT d.id, d.item_id, d.kind AS kind, d.deferred, d.batch_version,
                d.batch_state, d.batch_snoozed_until, d.scheduled_at,
                EXISTS (SELECT 1
                        FROM notification_deliveries s
                        WHERE s.user_id = d.user_id
                          AND s.item_id = d.item_id
                          AND s.kind = 'snooze'
                          AND d.batch_snoozed_until IS NOT NULL
                          AND s.occurrence_key = 'snooze:'
                              || floor(extract(epoch FROM d.batch_snoozed_until))::bigint
                          AND s.status = 'cancelled') AS snooze_cancelled,
                i.title, i.status AS item_status,
                i.deleted_at AS item_deleted_at, i.version AS item_version,
                i.due_at, i.due_date,
                l.name AS list_name, l.deleted_at AS list_deleted_at,
                l.is_archived AS list_archived, l.kind AS list_kind
         FROM notification_deliveries d
         LEFT JOIN items i ON i.id = d.item_id
         LEFT JOIN lists l ON l.id = i.list_id
         WHERE d.batch_id = $1
         ORDER BY d.scheduled_at, d.id",
    )
    .bind(batch_id)
    .fetch_all(conn)
    .await
}

/// Пометить все доставки задачи в сводном сообщении итогом действия.
pub async fn set_batch_state(
    conn: &mut PgConnection,
    batch_id: Uuid,
    item_id: Uuid,
    state: BatchState,
    snoozed_until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE notification_deliveries
         SET batch_state = $3, batch_snoozed_until = $4, updated_at = $5
         WHERE batch_id = $1 AND item_id = $2",
    )
    .bind(batch_id)
    .bind(item_id)
    .bind(state)
    .bind(snoozed_until)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

/// Параметры уведомления о назначении.
pub struct AssignmentNotice<'a> {
    /// Household элемента.
    pub household_id: Uuid,
    /// Элемент.
    pub item_id: Uuid,
    /// Автор действия.
    pub actor: &'a Actor,
    /// Исполнитель до изменения.
    pub previous_assignee: Option<Uuid>,
    /// Исполнитель после изменения.
    pub assignee: Option<Uuid>,
    /// Событие изменения; его id уникален для каждого назначения.
    pub event_id: Uuid,
    /// Собирать в сводное сообщение (массовое назначение или его отмена).
    pub batched: bool,
}

/// Поставить уведомление о назначении в текущей транзакции.
///
/// Уведомление нужно только при смене исполнителя и только если назначают не
/// самому себе. Ключ вхождения — id события изменения: A→B→A создаёт три
/// события и два уведомления для A, а повторный PATCH того же исполнителя не
/// меняет `assignee_user_id` и ничего не вставляет.
pub async fn notify_assignment(
    conn: &mut PgConnection,
    notice: &AssignmentNotice<'_>,
    now: DateTime<Utc>,
) -> Result<u64, DomainError> {
    if notice.previous_assignee == notice.assignee {
        return Ok(0);
    }

    // Новое назначение вытесняет ещё не доставленные уведомления о прежних
    // назначениях этого элемента, независимо от получателя. Иначе A→B→A до
    // первого тика оставил бы A два одинаковых сообщения.
    sqlx::query(
        "UPDATE notification_deliveries
         SET status = 'cancelled', updated_at = $2
         WHERE item_id = $1 AND kind = 'assignment' AND status = 'pending'",
    )
    .bind(notice.item_id)
    .bind(now)
    .execute(&mut *conn)
    .await?;

    let Some(assignee) = notice.assignee else {
        return Ok(0);
    };
    if notice.actor.user_id == Some(assignee) {
        return Ok(0);
    }

    let occurrence_key = notice.event_id.to_string();
    let delivery = NewDelivery {
        household_id: notice.household_id,
        user_id: assignee,
        item_id: Some(notice.item_id),
        kind: NotificationKind::Assignment,
        occurrence_key: &occurrence_key,
        origin_key: None,
        replaces_message_id: None,
        scheduled_at: now,
    };
    Ok(insert_with_flags(conn, &delivery, notice.batched, now)
        .await?
        .0)
}

/// Отметить сообщение уведомления окончательно убранным из чата.
///
/// `dismissed_at` ставится всем записям доставки, чья строка outbox доставила
/// это сообщение (`outbox_seq → outbox` с этими `chat_id` и `message_id`);
/// записи одного сводного сообщения делят `outbox_seq`, поэтому убираются все
/// его блоки сразу. Отметка нужна тем, кто правит отправленные сообщения позже
/// (0018, 0019): запись с `dismissed_at` они не трогают. Первая отметка
/// сохраняется — уже отмеченные записи не перезаписываются. Статус доставки,
/// `outbox_seq` и прочие поля не меняются; возвращается число отмеченных
/// записей. Автоудаление «✅ Выполнено» эту функцию не вызывает: оно отменяемо
/// (design, решение 3).
pub async fn mark_dismissed(
    conn: &mut PgConnection,
    chat_id: i64,
    message_id: i64,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE notification_deliveries d
         SET dismissed_at = $3
         FROM outbox o
         WHERE o.seq = d.outbox_seq
           AND o.chat_id = $1
           AND o.message_id = $2
           AND d.dismissed_at IS NULL",
    )
    .bind(chat_id)
    .bind(message_id)
    .bind(now)
    .execute(conn)
    .await?
    .rows_affected())
}

/// Отобрать и отметить убранными прежние отдельные напоминания получателя по
/// элементу за окно замены (0022, решение 1).
///
/// Выбираются доставленные (`sent`), не входящие в сводное сообщение
/// (`batch_id IS NULL`), ещё не убранные (`dismissed_at IS NULL`) и не
/// закрытые (`closed_at IS NULL`) обычные напоминания (`kind = 'reminder'`)
/// этого получателя по `item_id` (и задачи, и события) в `chat_id`,
/// отправленные не раньше `sent_since`. Найденные сообщения отмечаются
/// `dismissed_at = now` через [`mark_dismissed`], их `message_id` возвращаются
/// для поля `replaces` нового сообщения.
pub async fn replace_previous_reminders(
    conn: &mut PgConnection,
    user_id: Uuid,
    item_id: Uuid,
    exclude_delivery_id: Uuid,
    chat_id: i64,
    sent_since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Vec<i64>, sqlx::Error> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT o.message_id
         FROM notification_deliveries d
         JOIN outbox o ON o.seq = d.outbox_seq
         WHERE d.user_id = $1
           AND d.item_id = $2
           AND d.id <> $3
           AND d.kind = 'reminder'
           AND d.status = 'sent'
           AND d.batch_id IS NULL
           AND d.dismissed_at IS NULL
           AND d.closed_at IS NULL
           AND o.chat_id = $4
           AND o.message_id IS NOT NULL
           AND o.sent_at >= $5",
    )
    .bind(user_id)
    .bind(item_id)
    .bind(exclude_delivery_id)
    .bind(chat_id)
    .bind(sent_since)
    .fetch_all(&mut *conn)
    .await?;
    for id in &ids {
        mark_dismissed(conn, chat_id, *id, now).await?;
    }
    Ok(ids)
}

/// Заблокировать доставки сообщения уведомления для изменения (`FOR UPDATE`).
///
/// Выбираются записи, чья строка outbox доставила это сообщение
/// (`outbox_seq → outbox` с этими `chat_id` и `message_id` — сопоставление как
/// у [`mark_dismissed`]). Вызывается до выполнения или отмены задачи из
/// уведомления: отметка закрытия пишется в той же транзакции, а шаг
/// синхронизации (0018, решение 4) не перерисовывает сообщение, которое
/// прямо сейчас закрывают своим нажатием. Блокируются только записи доставки,
/// не outbox. Доставки сводного сообщения (`batch_id`) не трогаются: они делят
/// одну строку outbox, а синхронизация их не затрагивает. Возвращает число
/// заблокированных записей.
pub async fn lock_message_deliveries(
    conn: &mut PgConnection,
    chat_id: i64,
    message_id: i64,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT d.id
         FROM notification_deliveries d
         JOIN outbox o ON o.seq = d.outbox_seq
         WHERE o.chat_id = $1
           AND o.message_id = $2
           AND d.batch_id IS NULL
         FOR UPDATE OF d",
    )
    .bind(chat_id)
    .bind(message_id)
    .fetch_all(conn)
    .await?;
    Ok(rows.len() as u64)
}

/// Отметить доставки сообщения закрытыми по выполнению (0018, решение 4).
///
/// Записывает `closed_at`, `closed_reason = 'completed'` и `closed_by_event` —
/// id события выполнения из `completions::latest_for_item`. Сообщение уже
/// показывает «✅ Выполнено» (`show_done`), поэтому шаг синхронизации такие
/// доставки не трогает. Сопоставление с сообщением — как у [`mark_dismissed`];
/// доставки сводного сообщения (`batch_id`) не отмечаются. Возвращает число
/// отмеченных записей.
pub async fn mark_closed_completed(
    conn: &mut PgConnection,
    chat_id: i64,
    message_id: i64,
    event_id: Uuid,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE notification_deliveries d
         SET closed_at = $3, closed_reason = 'completed', closed_by_event = $4
         FROM outbox o
         WHERE o.seq = d.outbox_seq
           AND o.chat_id = $1
           AND o.message_id = $2
           AND d.batch_id IS NULL",
    )
    .bind(chat_id)
    .bind(message_id)
    .bind(now)
    .bind(event_id)
    .execute(conn)
    .await?
    .rows_affected())
}

/// Снять отметку закрытия с доставок сообщения (0018, решение 4).
///
/// Вызывается при успешной отмене выполнения из уведомления: сообщение снова
/// показывает напоминание, и шаг синхронизации снова может закрыть его, если
/// задачу выполнят не из него. Все три поля (`closed_at`, `closed_reason`,
/// `closed_by_event`) очищаются; доставки сводного сообщения (`batch_id`) не
/// трогаются. Возвращает число затронутых записей.
pub async fn clear_closed(
    conn: &mut PgConnection,
    chat_id: i64,
    message_id: i64,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE notification_deliveries d
         SET closed_at = NULL, closed_reason = NULL, closed_by_event = NULL
         FROM outbox o
         WHERE o.seq = d.outbox_seq
           AND o.chat_id = $1
           AND o.message_id = $2
           AND d.batch_id IS NULL",
    )
    .bind(chat_id)
    .bind(message_id)
    .execute(conn)
    .await?
    .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snooze_key_roundtrips_whole_seconds() {
        let at = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).expect("timestamp");
        assert_eq!(snooze_key_time(&snooze_key(at)), Some(at));
    }

    #[test]
    fn snooze_key_rejects_foreign_and_malformed_values() {
        assert_eq!(snooze_key_time("reminder:1800000000"), None);
        assert_eq!(snooze_key_time("snooze:not-a-number"), None);
        assert_eq!(snooze_key_time("snooze:"), None);
        assert_eq!(snooze_key_time(""), None);
    }
}
