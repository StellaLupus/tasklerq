//! Черновики capture: создание, правка, подтверждение и отмена.
//!
//! В `capture_drafts.parsed` лежат элементы «как есть» после очистки от
//! управляющих символов, в том числе невалидные: пользователь должен видеть
//! ошибку и исправить её. Создать из них что-либо можно только через
//! [`validate_items`]: каждое чтение и подтверждение заново проверяет элементы
//! по актуальному контексту household, поэтому «дата уже прошла» срабатывает и
//! для черновика, пролежавшего до утра.
//!
//! Все операции сами открывают транзакцию (вложенную, если вызывающая сторона
//! уже в транзакции) и берут блокировку строки черновика, так что параллельные
//! подтверждения выстраиваются в очередь и второе видит результат первого.

use chrono::{DateTime, Days, NaiveDate, NaiveTime, Utc};
use serde::de::Deserializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Connection, PgConnection};
use thiserror::Error;
use uuid::Uuid;

use super::context::CaptureContext;
use super::schema::{
    Clarification, ClarificationTopic, MAX_CLARIFICATIONS, MAX_ITEMS, ParsedResponse, RawItem,
    RawRecurrence, normalize_clarifications,
};
use super::validate::{DraftItem, ValidatedDraft, validate_items};
use crate::domain::error::DomainError;
use crate::domain::models::{
    Actor, CaptureMode, CaptureSource, DraftStatus, Field, Item, ItemSource, ItemStatus, ListKind,
};
use crate::domain::validation::{sanitize, validate_new_item};
use crate::storage::repositories::drafts::{self, Draft, NewDraft};
use crate::storage::repositories::{capture_requests, households, items, lists, users};

/// Максимум символов в склейке исходного текста черновика: то же ограничение,
/// что у `capture_drafts_raw_text_len`.
pub const MAX_RAW_TEXT_CHARS: usize = 2000;

/// Источник элементов, созданных из capture с данным источником.
pub fn item_source(source: CaptureSource) -> ItemSource {
    match source {
        CaptureSource::Telegram => ItemSource::Telegram,
        CaptureSource::HaVoice => ItemSource::HaVoice,
        CaptureSource::HaAutomation => ItemSource::HaAutomation,
        CaptureSource::Api | CaptureSource::Shortcut => ItemSource::Api,
    }
}

/// Ответ на вопрос о дате. Дата вычисляется в момент нажатия, а не при
/// отрисовке карточки: иначе карточка, пережившая полночь, записала бы вчерашний
/// день, и вопрос о прошедшей дате возник бы снова.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DueChoice {
    /// Сегодня по часовому поясу household.
    Today,
    /// Завтра по часовому поясу household.
    Tomorrow,
}

/// Причина, по которой операция над черновиком невозможна.
#[derive(Debug, Error)]
pub enum DraftError {
    /// Срок жизни черновика вышел.
    #[error("draft expired")]
    Expired,
    /// Черновик отменён.
    #[error("draft cancelled")]
    Cancelled,
    /// Черновик уже подтверждён.
    #[error("draft already applied")]
    Applied,
    /// Черновик ещё не подтверждён: отменять нечего.
    #[error("draft is not applied")]
    NotApplied,
    /// Окно отмены подтверждённого capture закрыто.
    #[error("undo window is closed")]
    UndoExpired,
    /// Элементы capture изменены после создания.
    #[error("capture items were changed")]
    Changed,
    /// В черновике нет элемента с таким номером.
    #[error("draft has no item {0}")]
    NoSuchItem(usize),
    /// Лимит уточняющих вопросов исчерпан: дальше только ручная правка.
    #[error("clarification limit is reached")]
    ClarificationLimit,
    /// Выбранный вариант не относится к текущей неоднозначности.
    #[error("clarification is not applicable")]
    NoClarification,
    /// Сохранить нельзя: черновик пуст или содержит невалидные элементы.
    /// Номера невалидных элементов; пустой список означает пустой черновик.
    #[error("draft cannot be saved")]
    Invalid(Vec<usize>),
    /// Ошибка домена или базы данных.
    #[error(transparent)]
    Domain(#[from] DomainError),
    /// Ошибка базы данных.
    #[error("database error")]
    Database(#[from] sqlx::Error),
}

/// Ошибка сохранения черновика вместе с ответом ключа идемпотентности.
///
/// Появляется только на пути с `responder`: ошибка сериализации ответа и
/// потеря резерва невозможны в [`create`], поэтому Telegram-код их не видит.
#[derive(Debug, Error)]
pub enum StoreError {
    /// Ошибка домена, базы данных или состояния черновика.
    #[error(transparent)]
    Draft(#[from] DraftError),
    /// Ответ capture не удалось сериализовать.
    #[error("capture response could not be serialized")]
    Serialize(#[from] serde_json::Error),
    /// Резерв ключа перехвачен другим запросом.
    #[error("the idempotency reservation was taken over by another request")]
    ReservationLost,
}

impl From<DomainError> for StoreError {
    fn from(error: DomainError) -> Self {
        Self::Draft(error.into())
    }
}

impl From<sqlx::Error> for StoreError {
    fn from(error: sqlx::Error) -> Self {
        Self::Draft(DraftError::Database(error))
    }
}

impl From<capture_requests::CompleteError> for StoreError {
    fn from(error: capture_requests::CompleteError) -> Self {
        match error {
            capture_requests::CompleteError::Lost => Self::ReservationLost,
            capture_requests::CompleteError::Database(error) => {
                Self::Draft(DraftError::Database(error))
            }
        }
    }
}

/// Содержимое `capture_drafts.parsed`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Stored {
    items: Vec<RawItem>,
    /// Уточнения хранятся парами «номер элемента, тема». Черновик прежнего
    /// формата держал здесь строки вопросов: они отбрасываются при чтении, а
    /// элементы и счётчик ответов читаются как обычно.
    #[serde(default, deserialize_with = "read_clarifications")]
    clarifications: Vec<Clarification>,
    /// Сколько уточняющих вопросов пользователь уже закрыл. Счётчик живёт в
    /// `parsed`, поэтому переживает перерисовку карточки и не требует миграции.
    #[serde(default)]
    clarifications_answered: u8,
}

/// Прочитать уточнения, пропуская записи прежнего формата (строки) и
/// испорченные значения. Остальное содержимое черновика не страдает.
fn read_clarifications<'de, D>(deserializer: D) -> Result<Vec<Clarification>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    let Value::Array(entries) = value else {
        return Ok(Vec::new());
    };
    Ok(entries
        .into_iter()
        .filter_map(|entry| serde_json::from_value(entry).ok())
        .collect())
}

impl Stored {
    fn from_parsed(parsed: ParsedResponse) -> Self {
        let ParsedResponse {
            items,
            clarifications,
            ..
        } = parsed;
        let mut stored = Self {
            items,
            clarifications: Vec::new(),
            clarifications_answered: 0,
        };
        stored.items.iter_mut().for_each(scrub);
        stored.clarifications = normalize_clarifications(&stored.items, clarifications, None);
        stored
    }

    fn read(draft: &Draft) -> Result<Self, DomainError> {
        let value = draft
            .parsed
            .clone()
            .ok_or_else(|| DomainError::Validation("draft has no content".into()))?;
        serde_json::from_value(value)
            .map_err(|_| DomainError::Validation("draft content is corrupted".into()))
    }

    fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_default()
    }
}

/// Построитель сериализованного ответа, который сохраняется в резерве ключа
/// идемпотентности в той же транзакции, что и строки capture. Ошибка
/// сериализации не превращается в `null`: вызывающая сторона получает её как
/// ошибку запроса.
pub type Responder<'a, T> = Box<dyn FnOnce(&T) -> Result<Value, serde_json::Error> + Send + 'a>;

/// Данные нового черновика.
#[derive(Debug, Clone)]
pub struct NewCapture {
    /// Идентификатор, зарезервированный вызывающей стороной (ключ
    /// идемпотентности); иначе генерируется новый.
    pub id: Option<Uuid>,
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
    /// Хеш тела запроса.
    pub request_hash: Option<String>,
    /// Исходный текст.
    pub raw_text: String,
    /// Разобранный ответ LLM.
    pub parsed: ParsedResponse,
    /// Черновик собран без LLM.
    pub fallback: bool,
    /// Версия промпта.
    pub prompt_version: Option<String>,
}

/// Черновик вместе с проверкой его элементов.
#[derive(Debug, Clone)]
pub struct DraftView {
    /// Строка черновика.
    pub draft: Draft,
    /// Элементы, проверенные по актуальному контексту.
    pub validated: ValidatedDraft,
    /// Те же элементы без проверки, в том же порядке: по ним форма правки
    /// заполняется и для невалидного элемента.
    pub raw: Vec<RawItem>,
    /// Уточнения модели парами «номер элемента, тема»; закрытые и устаревшие
    /// отброшены при сохранении.
    pub clarifications: Vec<Clarification>,
    /// Контекст, по которому шла проверка.
    pub context: CaptureContext,
    /// Сколько уточняющих вопросов уже закрыто.
    pub clarifications_answered: u8,
}

impl DraftView {
    /// Черновик ждёт подтверждения и не истёк.
    pub fn is_open(&self, now: DateTime<Utc>) -> bool {
        self.draft.status == DraftStatus::Pending && !self.draft.is_expired(now)
    }

    /// Сколько уточняющих вопросов ещё можно задать.
    pub fn clarifications_left(&self) -> usize {
        clarifications_left(self.clarifications_answered)
    }
}

fn clarifications_left(answered: u8) -> usize {
    MAX_CLARIFICATIONS.saturating_sub(usize::from(answered))
}

/// Результат подтверждения.
#[derive(Debug, Clone)]
pub struct Confirmed {
    /// Созданные элементы в порядке черновика.
    pub items: Vec<Item>,
    /// Черновик уже был подтверждён раньше: элементы не создавались заново.
    pub replayed: bool,
}

/// Результат применения внешнего `auto`.
#[derive(Debug, Clone)]
pub struct Applied {
    /// Строка `capture_drafts`; она же `capture_id` ответа.
    pub capture_id: Uuid,
    /// Созданные элементы в порядке разбора.
    pub items: Vec<Item>,
}

/// Правка элемента черновика. Строки — «как у LLM»: проверка идёт тем же
/// кодом, что и для ответа модели.
#[derive(Debug, Clone, Default)]
pub struct ItemEdit {
    /// Тип списка.
    pub target_kind: Option<ListKind>,
    /// Название списка.
    pub target_list: Field<String>,
    /// Название.
    pub title: Option<String>,
    /// Заметка.
    pub notes: Field<String>,
    /// Дата `YYYY-MM-DD`; `Null` снимает и время.
    pub due_date: Field<String>,
    /// Время `HH:MM`.
    pub due_time: Field<String>,
    /// Приоритет.
    pub priority: Field<String>,
    /// Исполнитель.
    pub assignee: Field<String>,
    /// Теги целиком.
    pub tags: Option<Vec<String>>,
    /// Количество.
    pub quantity: Field<f64>,
    /// Единица.
    pub unit: Field<String>,
    /// Подзадачи целиком.
    pub subtasks: Option<Vec<String>>,
    /// Повторение.
    pub recurrence: Field<RawRecurrence>,
}

/// Собрать контекст household для проверки: часовой пояс, списки, участники.
pub async fn load_context_for(
    conn: &mut PgConnection,
    household_id: Uuid,
    author_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<CaptureContext, DomainError> {
    let household = households::get(conn, household_id).await?;
    let all_lists = lists::list(conn, household_id).await?;
    let members = users::list_active(conn, household_id).await?;
    Ok(CaptureContext::new(&household.timezone, now, &all_lists, &members)?.with_author(author_id))
}

/// Сохранить черновик со сроком жизни 15 минут.
///
/// Без `responder` возможны только ошибки вставки (`Domain`), поэтому путь
/// возвращает [`DomainError`] и не маскирует недостижимые варианты под ошибку
/// валидации.
pub async fn create(
    conn: &mut PgConnection,
    capture: NewCapture,
    now: DateTime<Utc>,
) -> Result<Draft, DomainError> {
    drafts::insert(conn, new_draft(capture), now).await
}

/// Сохранить черновик и ответ для ключа идемпотентности одной транзакцией.
///
/// `responder` вызывается после вставки черновика, но до коммита, поэтому ответ
/// и `capture_drafts` коммитятся вместе. Вызывающая сторона должна передать
/// соединение внутри транзакции, чтобы обе записи были атомарны, и отметить
/// резерв через [`capture_requests::Reservation::settle`] после коммита.
pub async fn create_with_responder(
    conn: &mut PgConnection,
    capture: NewCapture,
    now: DateTime<Utc>,
    responder: Option<Responder<'_, Draft>>,
    mut reservation: Option<&mut capture_requests::Reservation>,
) -> Result<Draft, StoreError> {
    if let Some(reservation) = reservation.as_deref_mut() {
        reservation.verify(conn).await?;
    }
    let draft = drafts::insert(conn, new_draft(capture), now).await?;
    if let (Some(responder), Some(reservation)) = (responder, reservation) {
        let response = responder(&draft)?;
        reservation.complete(conn, &response, now).await?;
    }
    Ok(draft)
}

/// Строка `capture_drafts` из данных capture: общая часть [`create`],
/// [`create_with_responder`] и [`apply_auto`].
fn new_draft(capture: NewCapture) -> NewDraft {
    let stored = Stored::from_parsed(capture.parsed);
    let raw_text = sanitize(&capture.raw_text);
    // У нового черновика Telegram исходное сообщение — первая часть; внешний
    // capture частей не ведёт.
    let raw_parts = if capture.source == CaptureSource::Telegram {
        vec![raw_text.clone()]
    } else {
        Vec::new()
    };
    NewDraft {
        id: capture.id.unwrap_or_else(Uuid::now_v7),
        household_id: capture.household_id,
        user_id: capture.user_id,
        chat_id: capture.chat_id,
        source: capture.source,
        mode: capture.mode,
        idempotency_key: capture.idempotency_key,
        request_hash: capture.request_hash,
        raw_text,
        raw_parts,
        parsed: stored.to_value(),
        fallback: capture.fallback,
        prompt_version: capture.prompt_version,
    }
}

/// Сохранить разбор из Telegram: дописать в ожидающий черновик того же чата и
/// пользователя, если пределы позволяют, иначе создать новый.
///
/// Вызывающая сторона передаёт соединение уже открытой транзакции: выбор,
/// дописывание и запись задания должны быть атомарны. Транзакционная
/// advisory-блокировка чата сериализует два одновременно завершившихся
/// разбора: второй видит черновик первого, а не создаёт второй рядом.
pub async fn append_or_create(
    conn: &mut PgConnection,
    capture: NewCapture,
    now: DateTime<Utc>,
) -> Result<Draft, DomainError> {
    let Some(chat_id) = capture
        .chat_id
        .filter(|_| capture.source == CaptureSource::Telegram)
    else {
        return create(conn, capture, now).await;
    };

    drafts::lock_chat(conn, chat_id).await?;
    let pending = drafts::pending_telegram_for_update(
        conn,
        capture.household_id,
        chat_id,
        capture.user_id,
        now,
    )
    .await?;
    if let Some(draft) = pending
        && let Some(appended) = try_append(conn, draft, &capture, now).await?
    {
        return Ok(appended);
    }
    create(conn, capture, now).await
}

/// Дописать разбор в ожидающий черновик, если сумма укладывается в пределы.
///
/// `None` — пределы не позволяют, вызывающая сторона создаёт новый черновик.
async fn try_append(
    conn: &mut PgConnection,
    draft: Draft,
    capture: &NewCapture,
    now: DateTime<Utc>,
) -> Result<Option<Draft>, DomainError> {
    let Ok(mut stored) = Stored::read(&draft) else {
        // Повреждённый `parsed` не должен терять новый разбор: начинаем заново.
        tracing::warn!(
            draft_id = %draft.id,
            "draft content is corrupted; creating a new draft"
        );
        return Ok(None);
    };
    let mut added = Stored::from_parsed(capture.parsed.clone());
    if stored.items.len() + added.items.len() > MAX_ITEMS {
        return Ok(None);
    }

    let mut parts = if draft.raw_parts.is_empty() {
        if draft.raw_text.is_empty() {
            Vec::new()
        } else {
            vec![draft.raw_text.clone()]
        }
    } else {
        draft.raw_parts.clone()
    };
    parts.push(sanitize(&capture.raw_text));
    let raw_text = parts.join("\n");
    if raw_text.chars().count() > MAX_RAW_TEXT_CHARS {
        return Ok(None);
    }

    let offset = stored.items.len();
    stored.items.append(&mut added.items);
    // Сначала закрываем устаревшие вопросы по актуальному контексту: иначе
    // вопрос о списке, чьё имя уже существует, занимал бы лимит, и новые
    // уточнения отбрасывались бы. Вопросы при дописывании копятся: сверх
    // потолка новые отбрасываются, а номера элементов сдвигаются на число уже
    // имевшихся.
    let context = load_context_for(conn, draft.household_id, draft.user_id, now).await?;
    let mut clarifications = normalize_clarifications(
        &stored.items,
        std::mem::take(&mut stored.clarifications),
        Some(&context),
    );
    let capacity = MAX_CLARIFICATIONS.saturating_sub(clarifications.len());
    clarifications.extend(
        added
            .clarifications
            .into_iter()
            .map(|clarification| Clarification {
                item: clarification.item + offset,
                ..clarification
            })
            .take(capacity),
    );
    stored.clarifications = normalize_clarifications(&stored.items, clarifications, Some(&context));
    let parsed = stored.to_value();
    let expires_at = now + chrono::Duration::minutes(drafts::DRAFT_TTL_MINUTES);
    drafts::append(
        conn,
        draft.household_id,
        draft.id,
        &parsed,
        &raw_text,
        &parts,
        expires_at,
    )
    .await?;

    Ok(Some(Draft {
        parsed: Some(parsed),
        raw_text,
        raw_parts: parts,
        expires_at,
        ..draft
    }))
}

/// Черновик с проверенными элементами; чужой черновик — `NotFound`.
pub async fn view(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    now: DateTime<Utc>,
) -> Result<DraftView, DomainError> {
    let draft = drafts::get(conn, household_id, draft_id).await?;
    build_view(conn, draft, now).await
}

async fn build_view(
    conn: &mut PgConnection,
    draft: Draft,
    now: DateTime<Utc>,
) -> Result<DraftView, DomainError> {
    let context = load_context_for(conn, draft.household_id, draft.user_id, now).await?;
    build_view_with(draft, context)
}

fn build_view_with(draft: Draft, context: CaptureContext) -> Result<DraftView, DomainError> {
    let stored = Stored::read(&draft)?;
    let clarifications_answered = stored.clarifications_answered;
    // Уточнение о списке закрыто, только если названный список есть в
    // household: проверка идёт по актуальному контексту, а не по сохранённому
    // имени.
    let clarifications =
        normalize_clarifications(&stored.items, stored.clarifications.clone(), Some(&context));
    let raw = stored.items.clone();
    let validated = validate_items(
        &context,
        item_source(draft.source),
        ParsedResponse {
            items: stored.items,
            clarifications: stored.clarifications,
        },
    );
    Ok(DraftView {
        draft,
        validated,
        raw,
        clarifications,
        context,
        clarifications_answered,
    })
}

/// Исправить элемент черновика. Невалидный результат сохраняется: ошибки
/// покажутся в карточке, а сохранить черновик с ними нельзя.
pub async fn edit_item(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    index: usize,
    edit: ItemEdit,
    now: DateTime<Utc>,
) -> Result<DraftView, DraftError> {
    let mut tx = conn.begin().await?;
    let draft = open_for_change(&mut tx, household_id, draft_id, now).await?;
    let mut stored = Stored::read(&draft)?;
    let raw = stored
        .items
        .get_mut(index)
        .ok_or(DraftError::NoSuchItem(index))?;
    apply(raw, edit);
    let view = save_and_view(&mut tx, draft, stored, now).await?;
    tx.commit().await?;
    Ok(view)
}

/// Удалить элемент из черновика.
pub async fn remove_item(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    index: usize,
    now: DateTime<Utc>,
) -> Result<DraftView, DraftError> {
    let mut tx = conn.begin().await?;
    let draft = open_for_change(&mut tx, household_id, draft_id, now).await?;
    let mut stored = Stored::read(&draft)?;
    if index >= stored.items.len() {
        return Err(DraftError::NoSuchItem(index));
    }
    stored.items.remove(index);
    drop_item_clarifications(&mut stored.clarifications, index);
    let view = save_and_view(&mut tx, draft, stored, now).await?;
    tx.commit().await?;
    Ok(view)
}

/// Заменить элемент черновика целиком (результат формы правки).
pub async fn replace_item(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    index: usize,
    mut item: RawItem,
    now: DateTime<Utc>,
) -> Result<DraftView, DraftError> {
    let mut tx = conn.begin().await?;
    let draft = open_for_change(&mut tx, household_id, draft_id, now).await?;
    let mut stored = Stored::read(&draft)?;
    let slot = stored
        .items
        .get_mut(index)
        .ok_or(DraftError::NoSuchItem(index))?;
    scrub(&mut item);
    *slot = item;
    let view = save_and_view(&mut tx, draft, stored, now).await?;
    tx.commit().await?;
    Ok(view)
}

/// Ответ на вопрос «какой исполнитель?»: выбрать одного из кандидатов.
///
/// Ответ обновляет только черновик: LLM повторно не вызывается. Выбор
/// принимается лишь для участника, который сейчас действительно входит в
/// неоднозначный набор или в household, если вопрос задала модель. Ответ
/// расходует одну из трёх попыток уточнения.
pub async fn answer_assignee(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    index: usize,
    user_id: Uuid,
    now: DateTime<Utc>,
) -> Result<DraftView, DraftError> {
    answer(
        conn,
        household_id,
        draft_id,
        index,
        now,
        |item, clarifications, context| {
            if item.has_assignee_question() {
                return item.assignee_candidates.contains(&user_id);
            }
            has_clarification(clarifications, index, ClarificationTopic::Assignee)
                && context.members.iter().any(|member| member.id == user_id)
        },
        |_, raw| raw.assignee_id = Some(user_id),
    )
    .await
}

/// Ответ на вопрос о дате: выбрать «сегодня» или «завтра». Точную дату
/// пользователь задаёт в обычной форме правки.
///
/// Время не сбрасывается: ответ меняет только дату. Если время уже прошло,
/// карточка покажет отдельную ошибку `time_past`, а не молча сделает задачу
/// вседневной.
pub async fn answer_due_date(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    index: usize,
    choice: DueChoice,
    now: DateTime<Utc>,
) -> Result<DraftView, DraftError> {
    answer(
        conn,
        household_id,
        draft_id,
        index,
        now,
        has_date_question(index),
        |context, raw| {
            let today = context.today();
            let date = match choice {
                DueChoice::Today => today,
                DueChoice::Tomorrow => today.checked_add_days(Days::new(1)).unwrap_or(today),
            };
            raw.due_date = Some(date.format("%Y-%m-%d").to_string());
            clear_date_error(raw, "due_date");
        },
    )
    .await
}

/// Точный срок из экрана выбора даты: дата и, если названо, время.
///
/// Нужен событию, у которого ещё нет начала: форма правки элемента для события
/// появится в 8.3, а выбрать дату можно уже сейчас. Названное ранее время
/// сохраняется: экран выбирает дату, а «весь день» ставит отдельный ответ.
pub async fn answer_due_text(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    index: usize,
    date: NaiveDate,
    time: Option<NaiveTime>,
    now: DateTime<Utc>,
) -> Result<DraftView, DraftError> {
    answer(
        conn,
        household_id,
        draft_id,
        index,
        now,
        has_date_question(index),
        |_, raw| {
            raw.due_date = Some(date.format("%Y-%m-%d").to_string());
            if let Some(time) = time {
                raw.due_time = Some(time.format("%H:%M").to_string());
                raw.all_day = false;
            }
            clear_date_error(raw, "due_date");
        },
    )
    .await
}

/// Ответ на вопрос о времени: точное время `HH:MM`.
pub async fn answer_due_time(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    index: usize,
    time: NaiveTime,
    now: DateTime<Utc>,
) -> Result<DraftView, DraftError> {
    answer(
        conn,
        household_id,
        draft_id,
        index,
        now,
        |item, clarifications, _| {
            has_clarification(clarifications, index, ClarificationTopic::Time) && has_due_date(item)
        },
        |_, raw| {
            raw.due_time = Some(time.format("%H:%M").to_string());
            raw.all_day = false;
        },
    )
    .await
}

/// «Весь день»: время не задаётся, вопрос о времени закрыт.
pub async fn answer_all_day(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    index: usize,
    now: DateTime<Utc>,
) -> Result<DraftView, DraftError> {
    answer(
        conn,
        household_id,
        draft_id,
        index,
        now,
        |item, clarifications, _| {
            has_clarification(clarifications, index, ClarificationTopic::Time) && has_due_date(item)
        },
        |_, raw| {
            raw.all_day = true;
            raw.due_time = None;
        },
    )
    .await
}

/// Ответ на вопрос о списке: выбранный список нужного вида.
pub async fn answer_list(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    index: usize,
    list_id: Uuid,
    now: DateTime<Utc>,
) -> Result<DraftView, DraftError> {
    answer(
        conn,
        household_id,
        draft_id,
        index,
        now,
        |item, clarifications, context| {
            has_clarification(clarifications, index, ClarificationTopic::List)
                && context
                    .lists
                    .iter()
                    .any(|list| list.id == list_id && list.kind == item.kind)
        },
        |context, raw| {
            if let Some(list) = context.lists.iter().find(|list| list.id == list_id) {
                raw.target_list = Some(list.name.clone());
            }
        },
    )
    .await
}

/// Вопрос о дате: ошибка валидатора или уточнение модели для этого элемента.
fn has_date_question(
    index: usize,
) -> impl FnOnce(&DraftItem, &[Clarification], &CaptureContext) -> bool {
    move |item, clarifications, _| {
        item.has_date_question()
            || has_clarification(clarifications, index, ClarificationTopic::Date)
    }
}

fn has_clarification(
    clarifications: &[Clarification],
    index: usize,
    topic: ClarificationTopic,
) -> bool {
    clarifications
        .iter()
        .any(|clarification| clarification.item == index && clarification.topic == topic)
}

/// У элемента назван срок: только тогда вопрос о времени имеет смысл. Время
/// без даты валидатор отвергает, и ответить на такой вопрос было бы нечем.
fn has_due_date(item: &DraftItem) -> bool {
    item.effective_due_at.is_some() || item.effective_due_date.is_some()
}

/// Общая часть ответа на уточняющий вопрос: открыть черновик, проверить лимит
/// и актуальность вопроса, применить изменение и перечитать карточку.
async fn answer(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    index: usize,
    now: DateTime<Utc>,
    is_question: impl FnOnce(&DraftItem, &[Clarification], &CaptureContext) -> bool,
    apply: impl FnOnce(&CaptureContext, &mut RawItem),
) -> Result<DraftView, DraftError> {
    let mut tx = conn.begin().await?;
    let draft = open_for_change(&mut tx, household_id, draft_id, now).await?;
    let mut stored = Stored::read(&draft)?;
    ensure_clarification_left(&stored)?;

    let view = build_view(&mut tx, draft.clone(), now).await?;
    let checked = view
        .validated
        .items
        .get(index)
        .ok_or(DraftError::NoSuchItem(index))?;
    if !is_question(checked, &stored.clarifications, &view.context) {
        return Err(DraftError::NoClarification);
    }

    let raw = stored
        .items
        .get_mut(index)
        .ok_or(DraftError::NoSuchItem(index))?;
    apply(&view.context, raw);
    stored.clarifications_answered += 1;
    let view = save_and_view(&mut tx, draft, stored, now).await?;
    tx.commit().await?;
    Ok(view)
}

fn ensure_clarification_left(stored: &Stored) -> Result<(), DraftError> {
    if clarifications_left(stored.clarifications_answered) == 0 {
        Err(DraftError::ClarificationLimit)
    } else {
        Ok(())
    }
}

/// Записать изменённое содержимое и вернуть черновик с ним же, чтобы не
/// сериализовать `parsed` повторно.
///
/// Перед записью уточнения нормализуются: ответ или правка пользователя могли
/// заполнить поле, и тогда вопрос закрыт.
async fn persist(
    conn: &mut PgConnection,
    draft: Draft,
    stored: &mut Stored,
    context: &CaptureContext,
) -> Result<Draft, DraftError> {
    stored.clarifications = normalize_clarifications(
        &stored.items,
        std::mem::take(&mut stored.clarifications),
        Some(context),
    );
    let parsed = stored.to_value();
    drafts::set_parsed(conn, draft.household_id, draft.id, &parsed).await?;
    Ok(Draft {
        parsed: Some(parsed),
        ..draft
    })
}

async fn save_and_view(
    conn: &mut PgConnection,
    draft: Draft,
    mut stored: Stored,
    now: DateTime<Utc>,
) -> Result<DraftView, DraftError> {
    let context = load_context_for(conn, draft.household_id, draft.user_id, now).await?;
    let draft = persist(conn, draft, &mut stored, &context).await?;
    build_view_with(draft, context).map_err(DraftError::from)
}

/// Удалённый элемент больше не существует: его уточнения отбрасываются, а
/// номера следующих элементов сдвигаются.
fn drop_item_clarifications(clarifications: &mut Vec<Clarification>, index: usize) {
    clarifications.retain_mut(|clarification| {
        if clarification.item == index {
            return false;
        }
        if clarification.item > index {
            clarification.item -= 1;
        }
        true
    });
}

/// Подтвердить черновик: все элементы создаются одной транзакцией.
///
/// Повторное подтверждение возвращает элементы первого и ничего не создаёт.
/// При любой ошибке — включая отказ репозитория на середине — не создаётся ни
/// один элемент, а черновик остаётся ожидающим.
pub async fn confirm(
    conn: &mut PgConnection,
    household_id: Uuid,
    actor: &Actor,
    draft_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Confirmed, DraftError> {
    let mut tx = conn.begin().await?;
    let draft = drafts::get_for_update(&mut tx, household_id, draft_id).await?;

    match draft.status {
        DraftStatus::Applied => {
            let items = linked_items(&mut tx, household_id, draft_id).await?;
            return Ok(Confirmed {
                items,
                replayed: true,
            });
        }
        DraftStatus::Cancelled | DraftStatus::Rejected => return Err(DraftError::Cancelled),
        DraftStatus::Expired => return Err(DraftError::Expired),
        DraftStatus::Pending if draft.is_expired(now) => return Err(DraftError::Expired),
        DraftStatus::Pending => {}
    }

    let view = build_view(&mut tx, draft, now).await?;
    if !view.validated.is_valid() {
        let invalid = view
            .validated
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| !item.is_valid())
            .map(|(index, _)| index)
            .collect();
        return Err(DraftError::Invalid(invalid));
    }

    let mut created = create_items(
        &mut tx,
        household_id,
        &view.context,
        view.validated.items,
        actor,
        now,
    )
    .await?;

    let ids: Vec<Uuid> = created.iter().map(|item| item.id).collect();
    drafts::link_items(&mut tx, household_id, draft_id, &ids).await?;
    drafts::finish(&mut tx, household_id, draft_id, DraftStatus::Applied, now).await?;
    tx.commit().await?;

    // `capture_id` проставлен после чтения: возвращаем актуальные строки.
    for item in &mut created {
        item.capture_id = Some(draft_id);
    }
    Ok(Confirmed {
        items: created,
        replayed: false,
    })
}

/// Применить внешний `auto` одной транзакцией.
///
/// Строка `capture_drafts` сразу пишется в статусе `applied`, затем в той же
/// транзакции создаются элементы (вместе с их событиями) и привязываются к
/// capture. Любая ошибка откатывает всё: не остаётся ни элементов, ни событий,
/// ни строки capture. Ответ для ключа идемпотентности пишется в той же
/// транзакции через `responder`.
#[allow(clippy::too_many_arguments)]
pub async fn apply_auto(
    conn: &mut PgConnection,
    capture: NewCapture,
    actor: &Actor,
    context: &CaptureContext,
    items: Vec<DraftItem>,
    now: DateTime<Utc>,
    responder: Option<Responder<'_, Applied>>,
    mut reservation: Option<&mut capture_requests::Reservation>,
) -> Result<Applied, StoreError> {
    let household_id = capture.household_id;
    let current = new_draft(capture);

    let mut tx = conn.begin().await?;
    if let Some(reservation) = reservation.as_deref_mut() {
        reservation.verify(&mut tx).await?;
    }
    let draft = drafts::insert_applied(&mut tx, current, now).await?;

    let created = create_items(&mut tx, household_id, context, items, actor, now).await?;
    let ids: Vec<Uuid> = created.iter().map(|item| item.id).collect();
    drafts::link_items(&mut tx, household_id, draft.id, &ids).await?;

    let mut applied = Applied {
        capture_id: draft.id,
        items: created,
    };
    let mut completed = false;
    if let (Some(responder), Some(reservation)) = (responder, reservation.as_deref_mut()) {
        let response = responder(&applied)?;
        reservation.complete(&mut tx, &response, now).await?;
        completed = true;
    }

    tx.commit().await?;

    // Ответ и элементы закоммичены вместе: освобождать резерв нельзя, даже
    // если вызывающая сторона потом обнаружит расхождение в ответе.
    if completed && let Some(reservation) = reservation {
        reservation.settle();
    }

    for item in &mut applied.items {
        item.capture_id = Some(draft.id);
    }
    Ok(applied)
}

/// Создать элементы проверенного черновика в уже открытой транзакции.
///
/// Общая часть [`confirm`] и [`apply_auto`]: доменная проверка повторяется,
/// чтобы репозиторий и валидация не разошлись.
async fn create_items(
    conn: &mut PgConnection,
    household_id: Uuid,
    context: &CaptureContext,
    items: Vec<DraftItem>,
    actor: &Actor,
    now: DateTime<Utc>,
) -> Result<Vec<Item>, DraftError> {
    let today = context.today();
    let timezone = context.timezone.name();
    let mut created = Vec::with_capacity(items.len());
    for draft_item in items {
        let Some(mut new_item) = draft_item.item else {
            return Err(DraftError::Invalid(Vec::new()));
        };
        let list_kind = context
            .lists
            .iter()
            .find(|list| list.id == new_item.list_id)
            .map(|list| list.kind)
            .ok_or(DomainError::NotFound)?;
        if list_kind == ListKind::Shopping
            && let Field::Value(cat_id) = new_item.category_id
        {
            let exists: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM shopping_categories WHERE id = $1 AND household_id = $2 FOR KEY SHARE",
            )
            .bind(cat_id)
            .bind(household_id)
            .fetch_optional(&mut *conn)
            .await?;
            if exists.is_none() {
                new_item.category_id = Field::Missing;
            }
        }
        let list_id = new_item.list_id;
        let assignee = new_item.assignee_user_id;
        let validated = validate_new_item(list_kind, timezone, new_item, today)?;
        let item =
            items::create(conn, household_id, actor, list_id, validated, assignee, now).await?;
        created.push(item);
    }
    Ok(created)
}

/// Отменить черновик. Повторная отмена и отмена истёкшего — не ошибка;
/// подтверждённый черновик отменить нельзя (для этого есть undo).
pub async fn cancel(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), DraftError> {
    let mut tx = conn.begin().await?;
    let draft = drafts::get_for_update(&mut tx, household_id, draft_id).await?;
    match draft.status {
        DraftStatus::Applied => return Err(DraftError::Applied),
        DraftStatus::Pending => {
            drafts::finish(&mut tx, household_id, draft_id, DraftStatus::Cancelled, now).await?;
        }
        DraftStatus::Cancelled | DraftStatus::Expired | DraftStatus::Rejected => {}
    }
    tx.commit().await?;
    Ok(())
}

/// Отменить подтверждённый capture: мягко удалить все его элементы.
///
/// Возможно в течение [`items::UNDO_WINDOW_MINUTES`] после подтверждения и
/// только пока элементы не менялись (версия 1, не завершены). Повторная
/// отмена ничего не делает и возвращает пустой список.
pub async fn undo(
    conn: &mut PgConnection,
    household_id: Uuid,
    actor: &Actor,
    draft_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<Item>, DraftError> {
    let mut tx = conn.begin().await?;
    let draft = drafts::get_for_update(&mut tx, household_id, draft_id).await?;
    let applied_at = match (draft.status, draft.applied_at) {
        (DraftStatus::Applied, Some(applied_at)) => applied_at,
        _ => return Err(DraftError::NotApplied),
    };

    let live = linked_items(&mut tx, household_id, draft_id).await?;
    if live.is_empty() {
        return Ok(Vec::new());
    }
    if now - applied_at > chrono::Duration::minutes(items::UNDO_WINDOW_MINUTES) {
        return Err(DraftError::UndoExpired);
    }
    if live
        .iter()
        .any(|item| item.version != 1 || item.status != ItemStatus::Open)
    {
        return Err(DraftError::Changed);
    }

    let mut removed = Vec::with_capacity(live.len());
    for item in live {
        removed.push(items::soft_delete(&mut tx, household_id, actor, item.id, now).await?);
    }
    tx.commit().await?;
    Ok(removed)
}

/// Заблокировать черновик для правки: он должен ждать подтверждения.
async fn open_for_change(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Draft, DraftError> {
    let draft = drafts::get_for_update(conn, household_id, draft_id).await?;
    match draft.status {
        DraftStatus::Applied => Err(DraftError::Applied),
        DraftStatus::Cancelled | DraftStatus::Rejected => Err(DraftError::Cancelled),
        DraftStatus::Expired => Err(DraftError::Expired),
        DraftStatus::Pending if draft.is_expired(now) => Err(DraftError::Expired),
        DraftStatus::Pending => Ok(draft),
    }
}

/// Элементы подтверждённого capture; удалённые после создания пропускаются.
async fn linked_items(
    conn: &mut PgConnection,
    household_id: Uuid,
    draft_id: Uuid,
) -> Result<Vec<Item>, DraftError> {
    let mut found = Vec::new();
    for id in drafts::linked_item_ids(conn, household_id, draft_id).await? {
        match items::get(conn, household_id, id).await {
            Ok(item) => found.push(item),
            Err(DomainError::NotFound) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(found)
}

fn apply(raw: &mut RawItem, edit: ItemEdit) {
    if let Some(kind) = edit.target_kind {
        if raw.target_kind == ListKind::Shopping && kind != ListKind::Shopping {
            raw.category_id = Field::Missing;
        }
        raw.target_kind = kind;
    }
    if let Some(title) = edit.title {
        raw.title = title;
    }
    set(&mut raw.target_list, edit.target_list);
    if !matches!(edit.notes, Field::Missing) {
        clear_date_error(raw, "note_date");
    }
    set(&mut raw.notes, edit.notes);
    set(&mut raw.priority, edit.priority);
    set(&mut raw.assignee, edit.assignee);
    set(&mut raw.unit, edit.unit);
    if !matches!(edit.recurrence, Field::Missing) {
        clear_date_error(raw, "recurrence");
    }
    set(&mut raw.recurrence, edit.recurrence);
    // Срок без даты не бывает: сняв дату, снимаем и время.
    if matches!(edit.due_date, Field::Null) {
        raw.due_time = None;
        raw.all_day = false;
    }
    if !matches!(edit.due_date, Field::Missing) {
        clear_date_error(raw, "due_date");
    }
    set(&mut raw.due_date, edit.due_date);
    // Время задано — элемент больше не «весь день»: иначе `resolve_due`
    // проигнорирует время, и правка после ответа «Весь день» тихо потеряется.
    if matches!(&edit.due_time, Field::Value(_)) {
        raw.all_day = false;
    }
    set(&mut raw.due_time, edit.due_time);
    set(&mut raw.quantity, edit.quantity);
    if let Some(tags) = edit.tags {
        raw.tags = tags;
    }
    if let Some(subtasks) = edit.subtasks {
        raw.subtasks = subtasks;
    }
    scrub(raw);
}

fn set<T>(target: &mut Option<T>, field: Field<T>) {
    match field {
        Field::Missing => {}
        Field::Null => *target = None,
        Field::Value(value) => *target = Some(value),
    }
}

/// Снять ошибку выражения, когда пользователь исправил это поле.
///
/// У [`ItemEdit`] нет полей конца события, поэтому ошибку конца через него не
/// снять; редактор события заменяет элемент целиком.
fn clear_date_error(raw: &mut RawItem, field: &str) {
    raw.date_error.retain(|error| error.field != field);
}

/// Убрать управляющие символы: `\u{0}` не принимает ни `text`, ни `jsonb`.
fn scrub(raw: &mut RawItem) {
    let clean = |value: &mut String| *value = sanitize(value).trim().to_owned();
    let clean_opt = |value: &mut Option<String>| {
        if let Some(value) = value {
            *value = sanitize(value).trim().to_owned();
        }
    };
    clean(&mut raw.title);
    clean_opt(&mut raw.target_list);
    clean_opt(&mut raw.notes);
    clean_opt(&mut raw.due_date);
    clean_opt(&mut raw.due_time);
    clean_opt(&mut raw.priority);
    clean_opt(&mut raw.assignee);
    clean_opt(&mut raw.unit);
    raw.tags.iter_mut().for_each(clean);
    raw.subtasks.iter_mut().for_each(clean);
    if let Some(recurrence) = &mut raw.recurrence {
        clean_opt(&mut recurrence.freq);
        clean_opt(&mut recurrence.month_rule);
        clean_opt(&mut recurrence.until);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::schema::RawDateError;

    fn raw_with_date_error(field: &str) -> RawItem {
        RawItem {
            target_kind: ListKind::Tasks,
            target_list: None,
            title: "Дело".to_owned(),
            notes: None,
            due_date: None,
            due_time: None,
            all_day: false,
            end_date: None,
            end_time: None,
            date_error: vec![RawDateError {
                field: field.to_owned(),
            }],
            priority: None,
            assignee: None,
            assignee_id: None,
            category_id: Field::Missing,
            tags: Vec::new(),
            quantity: None,
            unit: None,
            subtasks: Vec::new(),
            recurrence: None,
        }
    }

    #[test]
    fn setting_the_time_clears_all_day() {
        let mut item = raw_with_date_error("due_date");
        item.all_day = true;
        item.due_date = Some("2026-11-11".to_owned());
        item.due_time = None;

        apply(
            &mut item,
            ItemEdit {
                due_time: Field::Value("14:00".to_owned()),
                ..ItemEdit::default()
            },
        );

        assert!(
            !item.all_day,
            "a named time must win over the earlier all-day answer"
        );
    }

    #[test]
    fn clearing_the_date_also_clears_all_day() {
        let mut item = raw_with_date_error("due_date");
        item.all_day = true;
        item.due_date = Some("2026-11-11".to_owned());

        apply(
            &mut item,
            ItemEdit {
                due_date: Field::Null,
                ..ItemEdit::default()
            },
        );

        assert!(!item.all_day);
        assert!(item.due_date.is_none());
    }

    #[test]
    fn editing_a_field_clears_only_its_own_date_error() {
        let mut item = raw_with_date_error("due_date");
        apply(
            &mut item,
            ItemEdit {
                due_date: Field::Value("2026-11-11".to_owned()),
                ..ItemEdit::default()
            },
        );
        assert!(item.date_error.is_empty());

        let mut item = raw_with_date_error("recurrence");
        apply(
            &mut item,
            ItemEdit {
                due_date: Field::Value("2026-11-11".to_owned()),
                ..ItemEdit::default()
            },
        );
        assert!(
            !item.date_error.is_empty(),
            "editing another field must keep the error"
        );

        let mut item = raw_with_date_error("note_date");
        apply(
            &mut item,
            ItemEdit {
                notes: Field::Value("приём 20 ноября".to_owned()),
                ..ItemEdit::default()
            },
        );
        assert!(item.date_error.is_empty());
    }

    #[test]
    fn fixing_the_start_keeps_the_note_date_error() {
        let mut item = raw_with_date_error("due_date");
        item.date_error.push(RawDateError {
            field: "note_date".to_owned(),
        });

        apply(
            &mut item,
            ItemEdit {
                due_date: Field::Value("2026-11-11".to_owned()),
                ..ItemEdit::default()
            },
        );

        let fields = item
            .date_error
            .iter()
            .map(|error| error.field.as_str())
            .collect::<Vec<_>>();
        assert_eq!(fields, ["note_date"]);
    }

    #[test]
    fn editing_the_recurrence_clears_its_date_error() {
        let mut item = raw_with_date_error("recurrence");
        apply(
            &mut item,
            ItemEdit {
                recurrence: Field::Value(RawRecurrence::default()),
                ..ItemEdit::default()
            },
        );
        assert!(item.date_error.is_empty());
    }

    #[test]
    fn switching_kind_from_shopping_clears_category_id() {
        let cat_id = Uuid::now_v7();
        for target_kind in [ListKind::Checklist, ListKind::Tasks, ListKind::Events] {
            let mut item = raw_with_date_error("due_date");
            item.target_kind = ListKind::Shopping;
            item.category_id = Field::Value(cat_id);

            apply(
                &mut item,
                ItemEdit {
                    target_kind: Some(target_kind),
                    ..ItemEdit::default()
                },
            );

            assert_eq!(item.target_kind, target_kind);
            assert_eq!(item.category_id, Field::Missing);
        }

        // Оставаясь на Shopping, category_id сохраняется.
        let mut same_kind = raw_with_date_error("due_date");
        same_kind.target_kind = ListKind::Shopping;
        same_kind.category_id = Field::Value(cat_id);
        apply(
            &mut same_kind,
            ItemEdit {
                target_kind: Some(ListKind::Shopping),
                ..ItemEdit::default()
            },
        );
        assert_eq!(same_kind.category_id, Field::Value(cat_id));
    }
}
