//! Исходящие сообщения: очередь, лимиты и доставка.
//!
//! Всё, что бот показывает пользователю вне мгновенного ответа на callback,
//! сначала записывается в `outbox` вместе с доменными эффектами, а доставляет
//! его отдельный воркер. Он соблюдает порядок сообщений чата, лимиты Telegram
//! (1 сообщение/сек на чат, 30/сек суммарно) и `retry_after` при `429`.
//!
//! Доставка — at-least-once: если Telegram принял сообщение, а ответ не дошёл
//! (таймаут) или транзакция не зафиксировалась, строка остаётся `pending` и
//! сообщение уйдёт повторно. `message_id` появляется только после успешной
//! отправки, поэтому защитить от такой копии нельзя; экраны при этом
//! выправляются сами: следующий экран редактирует активное сообщение чата.
//! Текст сообщения живёт в `payload` только до отправки: в `sent`, `skipped`
//! и `dead` он затирается.

use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, Utc};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use tokio::sync::{Notify, watch};

use super::api::{RichMessage, TelegramApi, TelegramError};
use super::queue::backoff;
use super::views;

/// Не больше одного сообщения в секунду в один чат.
pub const CHAT_INTERVAL: StdDuration = StdDuration::from_secs(1);
/// Не больше 30 сообщений в секунду суммарно.
pub const GLOBAL_PER_SECOND: usize = 30;
/// Максимум попыток доставки.
pub const MAX_ATTEMPTS: i32 = 5;
/// Сколько кандидатов рассматривается за один проход.
const BATCH: i64 = 50;

/// Насколько новый экран должен быть виден в чате.
///
/// Порядок вариантов значим: `derive(Ord)` использует его, когда
/// вытесняемые экраны наследуют самый сильный `placement`
/// (`InPlace < Visible < Fresh`). Более сильный режим должен побеждать при
/// любом порядке постановки в очередь.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    /// Править активное сообщение: кнопка нажата на самом якоре.
    InPlace,
    /// Править, если экран ещё виден, иначе прислать заново.
    #[default]
    Visible,
    /// Всегда присылать заново: `/start` и `/menu`.
    Fresh,
}

impl Placement {
    /// Разобрать `placement` из payload строки `screen`.
    ///
    /// Отсутствующее поле — старые строки — читается как [`Self::Visible`].
    /// Неизвестное значение не подменяется умолчанием: строка не разбирается
    /// и уходит в dead-letter как `invalid_payload`.
    fn from_payload(payload: &Value) -> Option<Self> {
        match payload.get("placement") {
            None => Some(Self::Visible),
            Some(value) => serde_json::from_value(value.clone()).ok(),
        }
    }
}

/// Разобрать `delete_after` из payload строки `message`.
///
/// Отсутствующее поле — `Some(None)` («без автоудаления»). Испорченное
/// значение (отрицательное, дробное, строка, больше `u32::MAX`) даёт `None`,
/// и вся строка уходит в `invalid_payload`.
fn delete_after_from_payload(payload: &Value) -> Option<Option<u32>> {
    match payload.get("delete_after") {
        None => Some(None),
        Some(seconds) => u32::try_from(seconds.as_u64()?).ok().map(Some),
    }
}

/// Экран навигации: HTML и правило видимости активного сообщения.
///
/// Поля закрыты намеренно: собрать [`Outgoing::Screen`] снаружи модуля нельзя,
/// поэтому экран ставится в очередь только через [`enqueue_screen`], который
/// держит общий с воркером доставки порядок блокировок `outbox` →
/// `telegram_views`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenMessage {
    html: String,
    placement: Placement,
}

/// Что отправить.
///
/// Без `Serialize`/`Deserialize`: иначе экран можно было бы собрать из JSON в
/// обход [`enqueue_screen`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outgoing {
    /// Экран навигации: редактирует активное сообщение чата или заменяет его.
    Screen(ScreenMessage),
    /// Новое самостоятельное сообщение.
    Message {
        /// HTML.
        html: String,
        /// RichMessage с кнопками (иначе обычное HTML-сообщение).
        rich: bool,
        /// Удалить сообщение через столько секунд после доставки.
        ///
        /// `None` — без автоудаления; так читаются старые строки без поля.
        delete_after: Option<u32>,
        /// Не показывать предпросмотр ссылки в клиенте Telegram.
        ///
        /// `false` — обычное поведение; так читаются старые строки без поля.
        disable_preview: bool,
        /// Id прежних сообщений этого чата, которые удаляются после доставки
        /// нового (0017, решение 5).
        ///
        /// Пустой вектор — без замены; так читаются старые строки без поля.
        replaces: Vec<i64>,
    },
    /// Редактирование конкретного сообщения (например, уведомления).
    Edit {
        /// Сообщение.
        message_id: i64,
        /// HTML RichMessage.
        html: String,
        /// Прислать правку новым сообщением, если исходное исчезло
        /// (`MessageGone`).
        ///
        /// `false` — правка без повторной отправки: строка завершается как
        /// `sent`, ничего не отправляется и не удаляется, вид чата не
        /// засыпается (0018, решение 3). `true` — прежнее поведение; так
        /// читаются старые строки без поля.
        resend_if_gone: bool,
    },
    /// Удаление сообщения (например, входящего текста пользователя).
    Delete {
        /// Сообщение.
        message_id: i64,
        /// Уборка сообщения бота: отказ удаления не засыпает вид чата.
        ///
        /// `false` — обычное удаление; так читаются старые строки без поля.
        cleanup: bool,
    },
    /// Носитель постоянной reply-клавиатуры (кнопка «🏠 Меню»).
    ///
    /// Отдельное сообщение с `reply_markup.keyboard`: клавиатура не может жить
    /// на экране навигации с inline-кнопками. После доставки id носителя
    /// запоминается, а прежний носитель чата удаляется (вариант A: сначала
    /// новый, затем удаление прежнего).
    Keyboard {
        /// HTML текста носителя.
        html: String,
        /// Раскладка кнопок по строкам: подписи уходят в `reply_markup.keyboard`.
        rows: Vec<Vec<String>>,
    },
}

impl Outgoing {
    fn kind(&self) -> &'static str {
        match self {
            Self::Screen { .. } => "screen",
            Self::Message { .. } => "message",
            Self::Edit { .. } => "edit",
            Self::Delete { .. } => "delete",
            Self::Keyboard { .. } => "keyboard",
        }
    }

    fn payload(&self) -> Value {
        match self {
            Self::Screen(ScreenMessage { html, placement }) => {
                json!({"html": html, "placement": placement})
            }
            Self::Message {
                html,
                rich,
                delete_after,
                disable_preview,
                replaces,
            } => {
                let mut payload = json!({"html": html, "rich": rich});
                if let Some(seconds) = delete_after {
                    payload["delete_after"] = json!(seconds);
                }
                if *disable_preview {
                    payload["disable_preview"] = json!(true);
                }
                if !replaces.is_empty() {
                    payload["replaces"] = json!(replaces);
                }
                payload
            }
            Self::Edit {
                message_id,
                html,
                resend_if_gone,
            } => {
                let mut payload = json!({"html": html, "message_id": message_id});
                // Как `cleanup`: в payload пишется только неумолчательное
                // значение; отсутствие поля читается как `true`.
                if !*resend_if_gone {
                    payload["resend_if_gone"] = json!(false);
                }
                payload
            }
            Self::Delete {
                message_id,
                cleanup,
            } => {
                let mut payload = json!({"message_id": message_id});
                if *cleanup {
                    payload["cleanup"] = json!(true);
                }
                payload
            }
            Self::Keyboard { html, rows } => json!({"html": html, "rows": rows}),
        }
    }

    fn from_row(kind: &str, payload: &Value) -> Option<Self> {
        match kind {
            "screen" => Some(Self::Screen(ScreenMessage {
                html: payload.get("html")?.as_str()?.to_owned(),
                placement: Placement::from_payload(payload)?,
            })),
            "message" => Some(Self::Message {
                html: payload.get("html")?.as_str()?.to_owned(),
                rich: payload
                    .get("rich")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                // Отсутствующее поле — «без автоудаления»: старые строки и все
                // обычные сообщения. Испорченное значение не подменяется
                // умолчанием: строка уходит в `invalid_payload`, иначе
                // сообщение с секретом осталось бы в чате без таймера.
                delete_after: delete_after_from_payload(payload)?,
                // Отсутствующее поле — «предпросмотр включён»: старые строки и
                // все обычные сообщения. Неверный тип не скрывает ссылку, но и
                // не делает строку мёртвой: это не секрет.
                disable_preview: payload
                    .get("disable_preview")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                // Отсутствующее поле — «без замены»: старые строки и все
                // обычные сообщения. Испорченное значение не подменяется
                // пустым списком: строка уходит в `invalid_payload`, как
                // испорченный `delete_after`, — поле велит удалить прежние
                // сообщения, и молча потерянный список оставил бы их в чате
                // без сигнала о поломке.
                replaces: match payload.get("replaces") {
                    None => Vec::new(),
                    Some(value) => serde_json::from_value(value.clone()).ok()?,
                },
            }),
            "edit" => Some(Self::Edit {
                message_id: payload.get("message_id")?.as_i64()?,
                html: payload.get("html")?.as_str()?.to_owned(),
                // Отсутствующее поле — повторная отправка при исчезновении:
                // старые строки. Неверный тип не делает строку мёртвой, как
                // `cleanup`.
                resend_if_gone: payload
                    .get("resend_if_gone")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            }),
            "delete" => Some(Self::Delete {
                message_id: payload.get("message_id")?.as_i64()?,
                // Отсутствующее поле — обычное удаление: старые строки.
                // Неверный тип не делает строку мёртвой, как `disable_preview`.
                cleanup: payload
                    .get("cleanup")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            }),
            "keyboard" => Some(Self::Keyboard {
                html: payload.get("html")?.as_str()?.to_owned(),
                // Раскладка — массив массивов строк. Испорченное значение не
                // подменяется умолчанием: строка уходит в `invalid_payload`,
                // как испорченный `delete_after`.
                rows: serde_json::from_value(payload.get("rows")?.clone()).ok()?,
            }),
            _ => None,
        }
    }
}

/// Поставить сообщение в очередь. Возвращает `seq` или `None`, если сообщение с
/// таким `dedupe_key` уже есть.
///
/// Экран ставится только через [`enqueue_screen`]: он держит общий с воркером
/// доставки порядок блокировок `outbox` → `telegram_views`.
pub async fn enqueue(
    conn: &mut PgConnection,
    chat_id: i64,
    outgoing: &Outgoing,
    dedupe_key: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<i64>, sqlx::Error> {
    enqueue_at(conn, chat_id, outgoing, dedupe_key, now, now).await
}

/// Поставить сообщение в очередь с временем выполнения `run_at`.
///
/// `now` — время постановки (`created_at`), `run_at` — когда строку можно
/// доставлять (`next_attempt_at`). Строка, изначально запланированная на
/// будущее, не блокирует очередь чата: `run_once` отличает её по
/// `next_attempt_at > now` и пустому `last_error`. Во всём остальном —
/// как [`enqueue`].
pub async fn enqueue_at(
    conn: &mut PgConnection,
    chat_id: i64,
    outgoing: &Outgoing,
    dedupe_key: Option<&str>,
    now: DateTime<Utc>,
    run_at: DateTime<Utc>,
) -> Result<Option<i64>, sqlx::Error> {
    let outgoing = if let Outgoing::Screen(screen) = outgoing {
        // Блокировка и вытеснение — один запрос: воркер не может доставить
        // строку между чтением `placement` и её вытеснением, иначе новый
        // экран унаследовал бы режим уже доставленного.
        //
        // Строки `outbox` берутся раньше записи `telegram_views`: воркер
        // доставки тоже сначала блокирует строку `outbox`, а затем пишет
        // `telegram_views`. Обратный порядок замыкал клинч; экраны ставятся
        // через [`enqueue_screen`], который держит этот порядок.
        //
        // Вытесняемая строка с неизвестным `placement` тоже уходит в
        // `skipped`: в выборе режима она не участвует и в dead-letter не
        // попадает.
        let pending: Vec<Value> = sqlx::query_scalar(
            "WITH evicted AS (
                 SELECT seq, payload FROM outbox
                 WHERE chat_id = $1 AND status = 'pending' AND kind = 'screen'
                   AND message_id IS NULL
                 FOR UPDATE
             ),
             skipped AS (
                 UPDATE outbox o
                 SET status = 'skipped', payload = jsonb_build_object('redacted', true)
                 FROM evicted e
                 WHERE o.seq = e.seq
             )
             SELECT payload FROM evicted",
        )
        .bind(chat_id)
        .fetch_all(&mut *conn)
        .await?;
        let placement = pending
            .iter()
            .filter_map(Placement::from_payload)
            .fold(screen.placement, std::cmp::max);

        Outgoing::Screen(ScreenMessage {
            html: screen.html.clone(),
            placement,
        })
    } else {
        outgoing.clone()
    };

    let seq: Option<i64> = sqlx::query_scalar(
        "INSERT INTO outbox (chat_id, kind, payload, dedupe_key, next_attempt_at, created_at)
         VALUES ($1, $2::outbox_kind, $3, $4, $5, $6)
         ON CONFLICT (dedupe_key) DO NOTHING
         RETURNING seq",
    )
    .bind(chat_id)
    .bind(outgoing.kind())
    .bind(outgoing.payload())
    .bind(dedupe_key)
    .bind(run_at)
    .bind(now)
    .fetch_optional(conn)
    .await?;

    Ok(seq)
}

/// Поставить экран в очередь и сохранить его состояние для перерисовки.
///
/// Экран заменяет все ещё не доставленные экраны того же чата: пользователю
/// нужно только актуальное состояние. Он наследует самый сильный `placement`
/// вытесненных экранов, чтобы `/start` (`fresh`) не потерялся, если до доставки
/// пришёл другой экран.
///
/// Обе записи должны идти в одной транзакции вызывающего. Порядок блокировок
/// важен: сначала строки `outbox` (вытеснение ожидающих экранов), затем
/// `telegram_views`. Воркер доставки блокирует строку `outbox` и только потом
/// пишет `telegram_views`; обратный порядок замыкал клинч между воркерами.
pub async fn enqueue_screen(
    conn: &mut PgConnection,
    chat_id: i64,
    view_key: &str,
    state: &Value,
    html: String,
    placement: Placement,
    now: DateTime<Utc>,
) -> Result<Option<i64>, sqlx::Error> {
    let seq = enqueue(
        conn,
        chat_id,
        &Outgoing::Screen(ScreenMessage { html, placement }),
        None,
        now,
    )
    .await?;
    views::set(conn, chat_id, view_key, state, now).await?;
    Ok(seq)
}

/// Есть ли в очереди ещё не доставленный носитель reply-клавиатуры для чата.
pub async fn has_pending_keyboard(
    conn: &mut PgConnection,
    chat_id: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM outbox
             WHERE chat_id = $1 AND status = 'pending' AND kind = 'keyboard'
         )",
    )
    .bind(chat_id)
    .fetch_one(conn)
    .await
}

/// Префикс ключа отложенного удаления «✅ Выполнено» без метки времени.
///
/// Заканчивается на `:`, поэтому сообщение 12 не задевает ключи сообщения 123.
/// Общий для [`notice_expire_key`] и [`cancel_scheduled_deletes`].
fn notice_expire_prefix(chat_id: i64, message_id: i64) -> String {
    format!("notice-expire:{chat_id}:{message_id}:")
}

/// Ключ отложенного удаления сообщения «✅ Выполнено» (0017, решение 4).
///
/// Метка времени в конце нужна потому, что `dedupe_key` уникален по таблице,
/// а повторное «Выполнено» после отмены ставит удаление снова.
pub fn notice_expire_key(chat_id: i64, message_id: i64, now: DateTime<Utc>) -> String {
    format!(
        "{}{}",
        notice_expire_prefix(chat_id, message_id),
        now.timestamp_millis()
    )
}

/// Ключ удаления прежнего сообщения при замене (0017, решение 5).
///
/// Детерминированный ключ делает постановку идемпотентной для всех путей
/// (доставка, отмена, сводное): повторная постановка того же id не создаёт
/// вторую строку.
pub fn replace_key(chat_id: i64, message_id: i64) -> String {
    format!("replace:{chat_id}:{message_id}")
}

/// Отменить отложенные удаления уборки сообщения (0017, решение 4).
///
/// «↩️ Отменить» переводит в `skipped` будущие (`next_attempt_at > now`)
/// `pending`-строки `delete` этого чата, чей `dedupe_key` начинается с
/// [`notice_expire_prefix`] этого сообщения. Поиск идёт по ключу: у ожидающей
/// строки `outbox.message_id` ещё пуст. Наступившие строки и удаления с другими
/// ключами не трогаются. Возвращает число отменённых строк.
pub async fn cancel_scheduled_deletes(
    conn: &mut PgConnection,
    chat_id: i64,
    message_id: i64,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    // Префикс собран из чисел и `:`, символов шаблона LIKE в нём нет.
    let pattern = format!("{}%", notice_expire_prefix(chat_id, message_id));
    Ok(sqlx::query(
        "UPDATE outbox
         SET status = 'skipped', last_error = 'cancelled',
             payload = jsonb_build_object('redacted', true)
         WHERE kind = 'delete' AND status = 'pending' AND chat_id = $1
           AND next_attempt_at > $2 AND dedupe_key LIKE $3",
    )
    .bind(chat_id)
    .bind(now)
    .bind(pattern)
    .execute(conn)
    .await?
    .rows_affected())
}

/// Состояние outbox.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Ждут доставки.
    pub pending: i64,
    /// Доставлены.
    pub sent: i64,
    /// Не доставлены после всех попыток.
    pub dead: i64,
}

/// Количество сообщений по статусам.
pub async fn counts(conn: &mut PgConnection) -> Result<Counts, sqlx::Error> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT status::text, count(*) FROM outbox GROUP BY status")
            .fetch_all(conn)
            .await?;

    let mut counts = Counts::default();
    for (status, count) in rows {
        match status.as_str() {
            "pending" => counts.pending = count,
            "sent" => counts.sent = count,
            "dead" => counts.dead = count,
            _ => {}
        }
    }
    Ok(counts)
}

/// Удалить завершённые сообщения (`sent`, `skipped`, `dead`), у которых момент
/// завершения старше `cutoff`: `sent_at` для отправленных, `dead_at` для
/// мёртвых и `created_at` для пропущенных (или при отсутствии `sent_at`/
/// `dead_at`). Ожидающие доставки (`pending`) остаются.
pub async fn purge(conn: &mut PgConnection, cutoff: DateTime<Utc>) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "DELETE FROM outbox
         WHERE status IN ('sent', 'skipped', 'dead')
           AND COALESCE(sent_at, dead_at, created_at) < $1",
    )
    .bind(cutoff)
    .execute(conn)
    .await?
    .rows_affected())
}

/// Ограничитель частоты исходящих сообщений.
///
/// Время передаётся снаружи, поэтому поведение проверяется без пауз.
#[derive(Debug, Default)]
pub struct RateLimiter {
    per_chat: HashMap<i64, Instant>,
    global: VecDeque<Instant>,
    paused_until: Option<Instant>,
}

impl RateLimiter {
    /// Занять слот для отправки в чат; `false` — отправлять пока нельзя.
    pub fn try_acquire(&mut self, chat_id: i64, now: Instant) -> bool {
        self.try_acquire_with(chat_id, now, true)
    }

    /// Занять слот для удаления сообщения.
    ///
    /// Удаление не расходует поминутную квоту чата: лимит Telegram «1
    /// сообщение в секунду» относится к отправке, а не к удалению. Общий лимит
    /// и пауза после `429` действуют и здесь.
    pub fn try_acquire_delete(&mut self, chat_id: i64, now: Instant) -> bool {
        self.try_acquire_with(chat_id, now, false)
    }

    fn try_acquire_with(&mut self, chat_id: i64, now: Instant, chat_quota: bool) -> bool {
        if self.paused_until.is_some_and(|until| now < until) {
            return false;
        }
        while self
            .global
            .front()
            .is_some_and(|sent| now.duration_since(*sent) >= StdDuration::from_secs(1))
        {
            self.global.pop_front();
        }
        if self.global.len() >= GLOBAL_PER_SECOND {
            return false;
        }
        if chat_quota
            && self
                .per_chat
                .get(&chat_id)
                .is_some_and(|last| now.duration_since(*last) < CHAT_INTERVAL)
        {
            return false;
        }

        if chat_quota {
            self.per_chat.insert(chat_id, now);
        }
        self.global.push_back(now);
        // Карта не растёт без границ: давно неактивные чаты забываются.
        if self.per_chat.len() > 4_096 {
            self.per_chat
                .retain(|_, last| now.duration_since(*last) < CHAT_INTERVAL);
        }
        true
    }

    /// Остановить все отправки до `until` (ответ `429`).
    pub fn pause_until(&mut self, until: Instant) {
        self.paused_until = Some(
            self.paused_until
                .map_or(until, |current| current.max(until)),
        );
    }
}

/// Итог обработки одного сообщения.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Доставлено.
    Sent,
    /// Пропущено: операция не имеет смысла (например, удаление невозможно).
    Skipped,
    /// Отложено: `429` или временная ошибка.
    Deferred,
    /// Попытки исчерпаны или ошибка постоянная.
    Dead,
    /// Нечего отправлять.
    Idle,
}

/// Воркер доставки.
pub struct OutboxWorker {
    pool: PgPool,
    api: Arc<dyn TelegramApi>,
    limiter: RateLimiter,
    only_chat: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Row {
    seq: i64,
    chat_id: i64,
    kind: String,
    payload: Value,
    attempts: i32,
    dedupe_key: Option<String>,
}

impl OutboxWorker {
    /// Создать воркер.
    pub fn new(pool: PgPool, api: Arc<dyn TelegramApi>) -> Self {
        Self {
            pool,
            api,
            limiter: RateLimiter::default(),
            only_chat: None,
        }
    }

    /// Доставлять только сообщения одного чата (для тестов).
    #[must_use]
    pub fn only_chat(mut self, chat_id: i64) -> Self {
        self.only_chat = Some(chat_id);
        self
    }

    /// Один проход: доставить всё, что готово и разрешено лимитами.
    /// Возвращает число доставленных сообщений.
    pub async fn run_once(
        &mut self,
        now: DateTime<Utc>,
        clock: Instant,
    ) -> Result<usize, sqlx::Error> {
        self.run_batch(now, clock, None).await
    }

    /// Проход с проверкой остановки между сообщениями пакета.
    ///
    /// Начатый `deliver_one` не прерывается: вызов Bot API, запись
    /// `message_id` и commit идут до конца. Сигнал проверяется перед следующим
    /// сообщением, иначе медленный API не давал бы поколению остановиться
    /// между пакетами.
    async fn run_batch(
        &mut self,
        now: DateTime<Utc>,
        clock: Instant,
        shutdown: Option<&watch::Receiver<bool>>,
    ) -> Result<usize, sqlx::Error> {
        // Головы очередей по чатам: следующее сообщение чата не обгоняет
        // предыдущее, даже если оно ждёт повтора после ошибки. Сообщение,
        // изначально запланированное на будущее (отложенное напоминание),
        // очередь не блокирует.
        let candidates: Vec<i64> = sqlx::query_scalar(
            "SELECT o.seq FROM outbox o
             WHERE o.status = 'pending' AND o.next_attempt_at <= $1
               AND ($3::bigint IS NULL OR o.chat_id = $3)
               AND NOT EXISTS (
                   SELECT 1 FROM outbox p
                   WHERE p.chat_id = o.chat_id AND p.status = 'pending' AND p.seq < o.seq
                     AND (p.next_attempt_at <= $1 OR p.last_error IS NOT NULL)
               )
             ORDER BY o.seq
             LIMIT $2",
        )
        .bind(now)
        .bind(BATCH)
        .bind(self.only_chat)
        .fetch_all(&self.pool)
        .await?;

        let mut sent = 0;
        for seq in candidates {
            if shutdown.is_some_and(|shutdown| *shutdown.borrow()) {
                break;
            }
            match self.deliver_one(seq, now, clock).await? {
                Delivery::Sent => sent += 1,
                Delivery::Skipped | Delivery::Deferred | Delivery::Dead | Delivery::Idle => {}
            }
        }
        Ok(sent)
    }

    async fn deliver_one(
        &mut self,
        seq: i64,
        now: DateTime<Utc>,
        clock: Instant,
    ) -> Result<Delivery, sqlx::Error> {
        // Префикс ключа дедупликации `Delete` прежнего носителя клавиатуры:
        // ключ создаётся при доставке `Keyboard` (см. ниже), а по префиксу
        // доставка отличает такое удаление от остальных.
        const KEYBOARD_DELETE_PREFIX: &str = "keyboard:";

        let mut tx = self.pool.begin().await?;
        // Строка блокируется на время вызова API: второй воркер её пропустит.
        let row: Option<Row> = sqlx::query_as(
            "SELECT seq, chat_id, kind::text AS kind, payload, attempts, dedupe_key
             FROM outbox
             WHERE seq = $1 AND status = 'pending' AND next_attempt_at <= $2
             FOR UPDATE SKIP LOCKED",
        )
        .bind(seq)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(Delivery::Idle);
        };
        let acquired = if row.kind == "delete" {
            self.limiter.try_acquire_delete(row.chat_id, clock)
        } else {
            self.limiter.try_acquire(row.chat_id, clock)
        };
        if !acquired {
            return Ok(Delivery::Idle);
        }

        let Some(outgoing) = Outgoing::from_row(&row.kind, &row.payload) else {
            mark_dead(&mut tx, row.seq, "invalid_payload", now).await?;
            tx.commit().await?;
            return Ok(Delivery::Dead);
        };

        // `Delete`, поставленный заменой носителя, удаляет служебное сообщение
        // бота, а не сообщение пользователя: его отказ не закапывает активный
        // экран (design, решение 3). Признак — префикс ключа дедупликации.
        let carrier_delete = matches!(outgoing, Outgoing::Delete { .. })
            && row
                .dedupe_key
                .as_deref()
                .is_some_and(|key| key.starts_with(KEYBOARD_DELETE_PREFIX));
        // Уборка сообщения бота (0017, решение 2): удаляемое сообщение не стоит
        // ниже якоря, поэтому отказ удаления не засыпает вид чата.
        let cleanup = matches!(outgoing, Outgoing::Delete { cleanup: true, .. });
        let skip_bury = carrier_delete || cleanup;

        // Страховка: удаление текущего носителя клавиатуры убирает клавиатуру,
        // поэтому такой `Delete` пропускается без вызова Telegram и без
        // `mark_buried`. Прежний носитель под защиту не попадает: к моменту его
        // доставки текущим уже стал новый id (вариант A).
        if let Outgoing::Delete { message_id, .. } = &outgoing
            && views::keyboard_message_id(&mut tx, row.chat_id).await? == Some(*message_id)
        {
            sqlx::query(
                "UPDATE outbox
                 SET status = 'skipped', last_error = 'keyboard_carrier',
                     payload = jsonb_build_object('redacted', true)
                 WHERE seq = $1",
            )
            .bind(row.seq)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            tracing::warn!(
                seq = row.seq,
                error = "keyboard_carrier",
                "outbox delete skipped: message is the keyboard carrier"
            );
            return Ok(Delivery::Skipped);
        }

        let result = deliver(self.api.as_ref(), &mut tx, &row, &outgoing, now).await;
        let outcome = match result {
            Ok(message_id) => {
                sqlx::query(
                    "UPDATE outbox
                     SET status = 'sent', message_id = $2, sent_at = $3, last_error = NULL,
                         payload = jsonb_build_object('redacted', true)
                     WHERE seq = $1",
                )
                .bind(row.seq)
                .bind(message_id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                // Новое самостоятельное сообщение встаёт ниже якоря: править
                // экран на месте больше нельзя. Правка (`edit`) признак не
                // меняет: сообщение уже было в чате. Носитель клавиатуры тоже
                // приходит новым сообщением ниже якоря.
                if matches!(
                    outgoing,
                    Outgoing::Message { .. } | Outgoing::Keyboard { .. }
                ) {
                    views::mark_buried(&mut tx, row.chat_id).await?;
                }
                // Автоудаление отсчитывается от фактической доставки, поэтому
                // строка ставится здесь же, в транзакции отметки `sent`.
                if let Outgoing::Message {
                    delete_after: Some(seconds),
                    ..
                } = &outgoing
                {
                    let key = format!("expire:{}:{message_id}", row.chat_id);
                    enqueue_at(
                        &mut tx,
                        row.chat_id,
                        &Outgoing::Delete {
                            message_id,
                            cleanup: false,
                        },
                        Some(&key),
                        now,
                        now + Duration::seconds(i64::from(*seconds)),
                    )
                    .await?;
                }
                // Замена (0017, решение 5): прежние сообщения удаляются только
                // после фактической доставки нового, поэтому строки ставятся
                // здесь же, в транзакции отметки `sent`. Ушедшее в `dead`
                // сообщение прежнее не удаляет. Дубликат ключа — не ошибка:
                // удаление этого id уже поставлено другим путём.
                if let Outgoing::Message { replaces, .. } = &outgoing {
                    for id in replaces {
                        // Новое сообщение не удаляет само себя.
                        if *id == message_id {
                            continue;
                        }
                        let key = replace_key(row.chat_id, *id);
                        enqueue_at(
                            &mut tx,
                            row.chat_id,
                            &Outgoing::Delete {
                                message_id: *id,
                                cleanup: true,
                            },
                            Some(&key),
                            now,
                            now,
                        )
                        .await?;
                    }
                }
                // Вариант A: носитель уже доставлен, теперь в той же транзакции
                // запоминаем его id и ставим удаление прежнего. Прежний id
                // читается в момент доставки, поэтому два носителя подряд
                // оставляют в чате только второй. Запись и постановка — только
                // после успешной отправки: повтор при временном сбое ничего не
                // меняет.
                if matches!(outgoing, Outgoing::Keyboard { .. }) {
                    let old =
                        views::set_keyboard_message(&mut tx, row.chat_id, message_id, now).await?;
                    if let Some(old) = old.filter(|old| *old != message_id) {
                        let key = format!("{KEYBOARD_DELETE_PREFIX}{}:{old}", row.chat_id);
                        enqueue_at(
                            &mut tx,
                            row.chat_id,
                            &Outgoing::Delete {
                                message_id: old,
                                cleanup: false,
                            },
                            Some(&key),
                            now,
                            now,
                        )
                        .await?;
                    }
                }
                Delivery::Sent
            }
            Err(TelegramError::RetryAfter(seconds)) => {
                let wait = i64::try_from(seconds).unwrap_or(i64::MAX).min(3_600);
                // `429` не считается неудачной попыткой: сообщение не теряется.
                sqlx::query(
                    "UPDATE outbox SET next_attempt_at = $2, last_error = 'retry_after'
                     WHERE seq = $1",
                )
                .bind(row.seq)
                .bind(now + Duration::seconds(wait))
                .execute(&mut *tx)
                .await?;
                self.limiter
                    .pause_until(clock + StdDuration::from_secs(wait.unsigned_abs()));
                Delivery::Deferred
            }
            Err(TelegramError::MessageUndeletable)
                if matches!(outgoing, Outgoing::Delete { .. }) =>
            {
                let code = TelegramError::MessageUndeletable.code();
                sqlx::query(
                    "UPDATE outbox
                     SET status = 'skipped', last_error = $2,
                         payload = jsonb_build_object('redacted', true)
                     WHERE seq = $1",
                )
                .bind(row.seq)
                .bind(code)
                .execute(&mut *tx)
                .await?;
                // Отказ удаления прежнего носителя или уборки считается
                // выполненным: это служебное сообщение бота, активный экран от
                // него не засыпает (design, решение 3; 0017, решение 2). У
                // остальных удалений сообщение пользователя осталось в чате:
                // следующий экран должен прийти новым сообщением. Строку вида
                // не создаём — без активного экрана `buried` не нужен
                // (см. `views`).
                if !skip_bury {
                    views::mark_buried(&mut tx, row.chat_id).await?;
                }
                tracing::warn!(
                    seq = row.seq,
                    error = code,
                    "outbox delete skipped: message cannot be deleted"
                );
                Delivery::Skipped
            }
            Err(error) if error.is_retryable() => {
                let attempts = row.attempts + 1;
                if attempts >= MAX_ATTEMPTS {
                    // Сообщение пользователя осталось в чате: следующий экран
                    // должен прийти новым сообщением. Прежний носитель и
                    // уборка — исключения: это служебные сообщения бота, экран
                    // от них не засыпает.
                    if matches!(outgoing, Outgoing::Delete { .. }) && !skip_bury {
                        views::mark_buried(&mut tx, row.chat_id).await?;
                    }
                    mark_dead(&mut tx, row.seq, error.code(), now).await?;
                    Delivery::Dead
                } else {
                    sqlx::query(
                        "UPDATE outbox
                         SET attempts = $2, next_attempt_at = $3, last_error = $4
                         WHERE seq = $1",
                    )
                    .bind(row.seq)
                    .bind(attempts)
                    .bind(now + backoff(attempts))
                    .bind(error.code())
                    .execute(&mut *tx)
                    .await?;
                    Delivery::Deferred
                }
            }
            Err(error) => {
                // Любой окончательный отказ удаления, кроме «сообщения нет»,
                // оставляет сообщение пользователя в чате. Прежний носитель и
                // уборка — исключения: это служебные сообщения бота, экран от
                // них не засыпает.
                if matches!(outgoing, Outgoing::Delete { .. }) && !skip_bury {
                    views::mark_buried(&mut tx, row.chat_id).await?;
                }
                mark_dead(&mut tx, row.seq, error.code(), now).await?;
                Delivery::Dead
            }
        };

        tx.commit().await?;
        Ok(outcome)
    }

    /// Цикл воркера до сигнала остановки.
    pub async fn run(mut self, wake: Arc<Notify>, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                return;
            }
            // Паника не должна молча останавливать доставку.
            let delivered =
                match AssertUnwindSafe(self.run_batch(Utc::now(), Instant::now(), Some(&shutdown)))
                    .catch_unwind()
                    .await
                {
                    Ok(Ok(delivered)) => delivered,
                    Ok(Err(error)) => {
                        tracing::error!(%error, "outbox pass failed");
                        0
                    }
                    Err(_) => {
                        tracing::error!("outbox pass panicked");
                        0
                    }
                };
            if delivered > 0 {
                continue;
            }
            tokio::select! {
                _ = shutdown.changed() => {}
                () = wake.notified() => {}
                () = tokio::time::sleep(StdDuration::from_millis(500)) => {}
            }
        }
    }
}

async fn mark_dead(
    conn: &mut PgConnection,
    seq: i64,
    code: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let rows = sqlx::query(
        "UPDATE outbox
         SET status = 'dead', last_error = $2, dead_at = $3,
             payload = jsonb_build_object('redacted', true)
         WHERE seq = $1",
    )
    .bind(seq)
    .bind(code)
    .bind(now)
    .execute(conn)
    .await?
    .rows_affected();
    if rows > 0 {
        // Единая метрика любого пути в dead-letter: код ошибки и seq, без
        // текста сообщения и токенов. Уровень `error` одинаков для всех
        // отказов, включая отказ Telegram: ручное разбирательство нужно в
        // каждом случае.
        crate::metrics::outbox_dead();
        tracing::error!(
            seq,
            error = code,
            metric = "outbox_dead",
            "outbox message moved to the dead-letter queue"
        );
    }
    Ok(())
}

/// Выполнить доставку. Возвращает `message_id` сообщения, в котором показан
/// результат.
async fn deliver(
    api: &dyn TelegramApi,
    conn: &mut PgConnection,
    row: &Row,
    outgoing: &Outgoing,
    now: DateTime<Utc>,
) -> Result<i64, TelegramError> {
    let db = |error: sqlx::Error| TelegramError::Transient(format!("database: {error}"));

    match outgoing {
        Outgoing::Screen(screen) => {
            let rich = RichMessage {
                html: screen.html.clone(),
            };
            let active = views::get(conn, row.chat_id).await.map_err(db)?;
            let target = active.as_ref().and_then(|view| view.message_id);
            let buried = active.as_ref().is_some_and(|view| view.buried);

            let old_id = match (target, screen.placement) {
                (Some(old_id), Placement::Fresh) => Some(old_id),
                (Some(old_id), Placement::Visible) if buried => Some(old_id),
                _ => None,
            };

            let (message_id, sent_new) = match old_id {
                Some(old_id) => {
                    let message_id = api.send_rich_message(row.chat_id, &rich).await?;
                    // Новый экран уже отправлен: любая ошибка удаления старого
                    // якоря (включая «нельзя удалить») не делает строку мёртвой.
                    let _ = api.delete_message(row.chat_id, old_id).await;
                    (message_id, true)
                }
                None => replace_or_send(api, row.chat_id, target, &rich, true).await?,
            };

            // Новое сообщение снимает признак засыпанности; правка на месте
            // оставляет его как было.
            let buried = !sent_new && buried;
            views::set_message(conn, row.chat_id, message_id, buried, now)
                .await
                .map_err(db)?;
            Ok(message_id)
        }
        Outgoing::Message {
            html,
            rich,
            disable_preview,
            ..
        } => {
            if *rich {
                api.send_rich_message(row.chat_id, &RichMessage { html: html.clone() })
                    .await
            } else {
                api.send_message(row.chat_id, html, *disable_preview).await
            }
        }
        Outgoing::Edit {
            message_id,
            html,
            resend_if_gone,
        } => {
            let rich = RichMessage { html: html.clone() };
            let (message_id, sent_new) =
                replace_or_send(api, row.chat_id, Some(*message_id), &rich, *resend_if_gone)
                    .await?;
            // Запасной путь отправил новое сообщение ниже якоря: как и при
            // доставке `message`, активный экран больше нельзя править на месте.
            if sent_new {
                views::mark_buried(conn, row.chat_id).await.map_err(db)?;
            }
            Ok(message_id)
        }
        Outgoing::Delete { message_id, .. } => {
            match api.delete_message(row.chat_id, *message_id).await {
                // «Удалять нечего» — тот же результат, что и успешное удаление.
                Ok(()) | Err(TelegramError::MessageGone) => Ok(*message_id),
                Err(error) => Err(error),
            }
        }
        Outgoing::Keyboard { html, rows } => {
            api.send_keyboard_message(row.chat_id, html, rows).await
        }
    }
}

/// Отредактировать сообщение; если это невозможно — удалить старое и отправить
/// новое. Флаг в результате говорит, что было отправлено новое сообщение.
///
/// `resend_if_gone = false` запрещает запасной путь: исчезнувшее сообщение
/// (`MessageGone`) не удаляется и не заменяется, результат — исходный id без
/// нового сообщения (0018, решение 3).
async fn replace_or_send(
    api: &dyn TelegramApi,
    chat_id: i64,
    target: Option<i64>,
    message: &RichMessage,
    resend_if_gone: bool,
) -> Result<(i64, bool), TelegramError> {
    let Some(message_id) = target else {
        return Ok((api.send_rich_message(chat_id, message).await?, true));
    };

    match api.edit_rich_message(chat_id, message_id, message).await {
        Ok(()) | Err(TelegramError::NotModified) => Ok((message_id, false)),
        Err(TelegramError::MessageGone) if !resend_if_gone => Ok((message_id, false)),
        Err(TelegramError::MessageGone) => {
            // Старое сообщение уже могло исчезнуть; ошибка удаления не мешает.
            let _ = api.delete_message(chat_id, message_id).await;
            Ok((api.send_rich_message(chat_id, message).await?, true))
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_allows_one_message_per_second_per_chat() {
        let mut limiter = RateLimiter::default();
        let start = Instant::now();

        assert!(limiter.try_acquire(1, start));
        assert!(!limiter.try_acquire(1, start + StdDuration::from_millis(900)));
        assert!(limiter.try_acquire(2, start + StdDuration::from_millis(900)));
        assert!(limiter.try_acquire(1, start + StdDuration::from_millis(1_000)));
    }

    #[test]
    fn limiter_caps_global_rate_at_thirty_per_second() {
        let mut limiter = RateLimiter::default();
        let start = Instant::now();

        for chat in 0..30 {
            assert!(limiter.try_acquire(chat, start));
        }
        assert!(!limiter.try_acquire(100, start + StdDuration::from_millis(500)));
        assert!(limiter.try_acquire(100, start + StdDuration::from_secs(1)));
    }

    #[test]
    fn limiter_pause_blocks_every_chat() {
        let mut limiter = RateLimiter::default();
        let start = Instant::now();

        limiter.pause_until(start + StdDuration::from_secs(5));
        assert!(!limiter.try_acquire(1, start + StdDuration::from_secs(4)));
        assert!(limiter.try_acquire(1, start + StdDuration::from_secs(5)));
    }

    #[test]
    fn limiter_delete_does_not_take_the_chat_quota() {
        let mut limiter = RateLimiter::default();
        let start = Instant::now();

        assert!(limiter.try_acquire_delete(1, start));
        assert!(
            limiter.try_acquire(1, start),
            "an edit after deleting a message in the same chat must not wait a second"
        );
    }

    #[test]
    fn limiter_delete_counts_towards_the_global_limit() {
        let mut limiter = RateLimiter::default();
        let start = Instant::now();

        for chat in 0..GLOBAL_PER_SECOND {
            assert!(limiter.try_acquire_delete(i64::try_from(chat).expect("chat"), start));
        }
        assert!(
            !limiter.try_acquire(10_000, start + StdDuration::from_millis(500)),
            "deletes must fill the global per-second limit"
        );
        assert!(limiter.try_acquire(10_000, start + StdDuration::from_secs(1)));
    }

    #[test]
    fn limiter_pause_blocks_deletes_too() {
        let mut limiter = RateLimiter::default();
        let start = Instant::now();

        limiter.pause_until(start + StdDuration::from_secs(5));
        assert!(!limiter.try_acquire_delete(1, start + StdDuration::from_secs(4)));
        assert!(limiter.try_acquire_delete(1, start + StdDuration::from_secs(5)));
    }

    #[test]
    fn outgoing_round_trips_through_rows() {
        for outgoing in [
            Outgoing::Screen(ScreenMessage {
                html: "a".into(),
                placement: Placement::Visible,
            }),
            Outgoing::Message {
                html: "b".into(),
                rich: true,
                delete_after: None,
                disable_preview: false,
                replaces: Vec::new(),
            },
            Outgoing::Message {
                html: "b".into(),
                rich: false,
                delete_after: Some(3_600),
                disable_preview: false,
                replaces: Vec::new(),
            },
            Outgoing::Message {
                html: "b".into(),
                rich: false,
                delete_after: Some(900),
                disable_preview: true,
                replaces: Vec::new(),
            },
            Outgoing::Message {
                html: "b".into(),
                rich: true,
                delete_after: None,
                disable_preview: false,
                replaces: vec![5, 6],
            },
            Outgoing::Edit {
                message_id: 7,
                html: "c".into(),
                resend_if_gone: true,
            },
            Outgoing::Edit {
                message_id: 7,
                html: "c".into(),
                resend_if_gone: false,
            },
            Outgoing::Delete {
                message_id: 8,
                cleanup: false,
            },
            Outgoing::Delete {
                message_id: 9,
                cleanup: true,
            },
            Outgoing::Keyboard {
                html: "d".into(),
                rows: vec![vec!["🏠 Меню".into()]],
            },
        ] {
            assert_eq!(
                Outgoing::from_row(outgoing.kind(), &outgoing.payload()),
                Some(outgoing)
            );
        }
    }

    #[test]
    fn edit_row_without_resend_if_gone_reads_as_true() {
        assert_eq!(
            Outgoing::from_row("edit", &json!({"html": "a", "message_id": 7})),
            Some(Outgoing::Edit {
                message_id: 7,
                html: "a".into(),
                resend_if_gone: true,
            })
        );
    }

    #[test]
    fn edit_row_with_resend_if_gone_false_reads_as_false() {
        assert_eq!(
            Outgoing::from_row(
                "edit",
                &json!({"html": "a", "message_id": 7, "resend_if_gone": false})
            ),
            Some(Outgoing::Edit {
                message_id: 7,
                html: "a".into(),
                resend_if_gone: false,
            })
        );
    }

    #[test]
    fn edit_row_with_invalid_resend_if_gone_is_not_dead() {
        for value in [json!("false"), json!(0), json!(null), json!({})] {
            assert_eq!(
                Outgoing::from_row(
                    "edit",
                    &json!({"html": "a", "message_id": 7, "resend_if_gone": value})
                ),
                Some(Outgoing::Edit {
                    message_id: 7,
                    html: "a".into(),
                    resend_if_gone: true,
                }),
                "resend_if_gone {value} must fall back to the default, not kill the row"
            );
        }
    }

    #[test]
    fn keyboard_payload_contains_rows() {
        let outgoing = Outgoing::Keyboard {
            html: "носитель".into(),
            rows: vec![vec!["🏠 Меню".into()], vec!["a".into(), "b".into()]],
        };
        assert_eq!(
            outgoing.payload(),
            json!({"html": "носитель", "rows": [["🏠 Меню"], ["a", "b"]]})
        );
    }

    #[test]
    fn keyboard_row_with_invalid_rows_is_not_parsed() {
        for rows in [
            json!("abc"),
            json!([1, 2]),
            json!([["a"], "b"]),
            json!({"a": "b"}),
        ] {
            assert_eq!(
                Outgoing::from_row("keyboard", &json!({"html": "a", "rows": rows})),
                None,
                "rows {rows} must become invalid_payload, not a keyboard"
            );
        }
        assert_eq!(
            Outgoing::from_row("keyboard", &json!({"rows": [["a"]]})),
            None,
            "a keyboard without html must become invalid_payload"
        );
    }

    #[test]
    fn screen_round_trips_every_placement() {
        for placement in [Placement::InPlace, Placement::Visible, Placement::Fresh] {
            let outgoing = Outgoing::Screen(ScreenMessage {
                html: "a".into(),
                placement,
            });
            assert_eq!(
                Outgoing::from_row(outgoing.kind(), &outgoing.payload()),
                Some(outgoing)
            );
        }
    }

    #[test]
    fn screen_row_without_placement_reads_as_visible() {
        assert_eq!(
            Outgoing::from_row("screen", &json!({"html": "a"})),
            Some(Outgoing::Screen(ScreenMessage {
                html: "a".into(),
                placement: Placement::Visible,
            }))
        );
    }

    #[test]
    fn screen_row_with_unknown_placement_is_not_parsed() {
        assert_eq!(
            Outgoing::from_row("screen", &json!({"html": "a", "placement": "sometimes"})),
            None,
            "an unknown placement must become invalid_payload, not visible"
        );
    }

    #[test]
    fn placement_order_reflects_visibility_strength() {
        assert!(Placement::InPlace < Placement::Visible);
        assert!(Placement::Visible < Placement::Fresh);
    }

    #[test]
    fn message_row_without_delete_after_reads_as_no_auto_delete() {
        assert_eq!(
            Outgoing::from_row("message", &json!({"html": "a", "rich": true})),
            Some(Outgoing::Message {
                html: "a".into(),
                rich: true,
                delete_after: None,
                disable_preview: false,
                replaces: Vec::new(),
            })
        );
    }

    #[test]
    fn message_row_with_invalid_delete_after_is_not_parsed() {
        for delete_after in [
            json!(-1),
            json!("abc"),
            json!(1.5),
            json!(u64::from(u32::MAX) + 1),
        ] {
            assert_eq!(
                Outgoing::from_row(
                    "message",
                    &json!({"html": "a", "rich": true, "delete_after": delete_after})
                ),
                None,
                "delete_after {delete_after} must become invalid_payload, not no auto delete"
            );
        }
    }

    #[test]
    fn message_payload_has_delete_after_only_when_set() {
        let plain = Outgoing::Message {
            html: "a".into(),
            rich: false,
            delete_after: None,
            disable_preview: false,
            replaces: Vec::new(),
        };
        assert_eq!(plain.payload(), json!({"html": "a", "rich": false}));

        let expiring = Outgoing::Message {
            html: "a".into(),
            rich: false,
            delete_after: Some(3_600),
            disable_preview: false,
            replaces: Vec::new(),
        };
        assert_eq!(
            expiring.payload(),
            json!({"html": "a", "rich": false, "delete_after": 3_600})
        );
    }

    #[test]
    fn message_payload_disables_the_preview_only_when_set() {
        let hidden = Outgoing::Message {
            html: "a".into(),
            rich: false,
            delete_after: Some(900),
            disable_preview: true,
            replaces: Vec::new(),
        };
        assert_eq!(
            hidden.payload(),
            json!({"html": "a", "rich": false, "delete_after": 900, "disable_preview": true})
        );
        assert_eq!(
            Outgoing::from_row("message", &json!({"html": "a", "disable_preview": true})),
            Some(Outgoing::Message {
                html: "a".into(),
                rich: false,
                delete_after: None,
                disable_preview: true,
                replaces: Vec::new(),
            })
        );
        assert_eq!(
            Outgoing::from_row("message", &json!({"html": "a", "disable_preview": "yes"})),
            Some(Outgoing::Message {
                html: "a".into(),
                rich: false,
                delete_after: None,
                disable_preview: false,
                replaces: Vec::new(),
            }),
            "a broken flag must not hide the link nor kill the row"
        );
    }

    #[test]
    fn message_row_without_replaces_reads_as_no_replacement() {
        assert_eq!(
            Outgoing::from_row("message", &json!({"html": "a", "rich": true})),
            Some(Outgoing::Message {
                html: "a".into(),
                rich: true,
                delete_after: None,
                disable_preview: false,
                replaces: Vec::new(),
            })
        );
    }

    #[test]
    fn message_row_with_invalid_replaces_is_not_parsed() {
        for replaces in [
            json!("abc"),
            json!(5),
            json!([1, "a"]),
            json!([1.5]),
            json!({"a": 1}),
        ] {
            assert_eq!(
                Outgoing::from_row(
                    "message",
                    &json!({"html": "a", "rich": true, "replaces": replaces})
                ),
                None,
                "replaces {replaces} must become invalid_payload, not no replacement"
            );
        }
    }

    #[test]
    fn message_payload_has_replaces_only_when_non_empty() {
        let plain = Outgoing::Message {
            html: "a".into(),
            rich: false,
            delete_after: None,
            disable_preview: false,
            replaces: Vec::new(),
        };
        assert_eq!(plain.payload(), json!({"html": "a", "rich": false}));

        let replacing = Outgoing::Message {
            html: "a".into(),
            rich: false,
            delete_after: None,
            disable_preview: false,
            replaces: vec![5, 6],
        };
        assert_eq!(
            replacing.payload(),
            json!({"html": "a", "rich": false, "replaces": [5, 6]})
        );
    }

    #[test]
    fn replace_key_contains_chat_and_message() {
        assert_eq!(replace_key(-100_123, 42), "replace:-100123:42");
    }

    #[test]
    fn delete_payload_has_cleanup_only_when_set() {
        let plain = Outgoing::Delete {
            message_id: 8,
            cleanup: false,
        };
        assert_eq!(plain.payload(), json!({"message_id": 8}));

        let cleanup = Outgoing::Delete {
            message_id: 8,
            cleanup: true,
        };
        assert_eq!(cleanup.payload(), json!({"message_id": 8, "cleanup": true}));
    }

    #[test]
    fn notice_expire_key_contains_chat_message_and_millis() {
        let now = DateTime::from_timestamp_millis(1_700_000_000_123).expect("time");
        assert_eq!(
            notice_expire_key(-100_123, 42, now),
            "notice-expire:-100123:42:1700000000123"
        );
    }

    #[test]
    fn delete_row_without_cleanup_reads_as_regular_delete() {
        assert_eq!(
            Outgoing::from_row("delete", &json!({"message_id": 8})),
            Some(Outgoing::Delete {
                message_id: 8,
                cleanup: false,
            }),
            "old rows without the field must read as a regular delete"
        );
        assert_eq!(
            Outgoing::from_row("delete", &json!({"message_id": 8, "cleanup": true})),
            Some(Outgoing::Delete {
                message_id: 8,
                cleanup: true,
            })
        );
        assert_eq!(
            Outgoing::from_row("delete", &json!({"message_id": 8, "cleanup": "yes"})),
            Some(Outgoing::Delete {
                message_id: 8,
                cleanup: false,
            }),
            "a broken flag must not kill the row"
        );
    }
}
