//! Сборка HTTP-роутера.

use std::sync::Arc;

use axum::Router;
use axum::routing::{get, post};
use chrono::{DateTime, Utc};
use sqlx::PgPool;

use super::api;
use super::api::capture::CaptureState;
use super::error::ApiError;
use super::health;
use super::metrics;
use super::middleware::request_id;
use crate::capture::slot_status::LlmSlotHealth;
use crate::config::TenancyMode;
use crate::llm::LlmHandle;
use crate::security_audit::Audit;
use crate::settings::crypto::SecretCipher;
use crate::telegram::webhook::{self, Ingress, IngressSlot};

/// Состояние приложения, доступное обработчикам.
#[derive(Clone)]
pub struct AppState {
    /// Пул соединений PostgreSQL.
    pub pool: PgPool,
    /// Журнал событий безопасности.
    pub audit: Audit,
    /// Приём Telegram webhook и признак смены поколения; приём пуст, если
    /// webhook выключен или идёт переключение.
    pub telegram: IngressSlot,
    /// Допустимый возраст необработанного обновления Telegram; `None`, если
    /// воркер обновлений не запущен и очередь не проверяется.
    pub queue_lag_limit: Option<chrono::Duration>,
    /// Режим размещения: `/health/ready` считает предупреждения только в
    /// `single`. Боевой путь выставляет значение из `config.tenancy.mode`.
    pub tenancy_mode: TenancyMode,
    /// Внешний capture; `None`, если маршрут выключен.
    pub capture: Option<CaptureState>,
    /// Статус проверки слотов LLM; без цепочки в снимке статусов нет.
    pub llm_slots: std::sync::Arc<LlmSlotHealth>,
    /// Ключи шифрования для проверки сохранённых секретов в `/health/ready`.
    /// По умолчанию ключей нет: тестовая сборка не читает чужие секреты.
    pub secret_cipher: SecretCipher,
    /// Источник текущего времени (по умолчанию `Utc::now`; подменяется в тестах).
    pub clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
}

impl AppState {
    /// Создать состояние из пула и общего журнала событий безопасности.
    ///
    /// Журнал передаётся аргументом, чтобы production-путь не мог случайно
    /// создать отдельное состояние подавления: [`crate::app::build_application`]
    /// собирает один `Audit` на процесс и передаёт его сюда, в воркеры и бота.
    pub fn new(pool: PgPool, audit: Audit) -> Self {
        Self {
            audit,
            pool,
            telegram: IngressSlot::default(),
            queue_lag_limit: None,
            tenancy_mode: TenancyMode::Single,
            capture: None,
            llm_slots: std::sync::Arc::new(LlmSlotHealth::new(LlmHandle::empty())),
            secret_cipher: SecretCipher::new(None, None),
            clock: Arc::new(Utc::now),
        }
    }

    /// Задать источник текущего времени для детерминированных HTTP-тестов.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    /// Текущее время согласно настроенному источнику `clock`.
    pub fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    /// Включить `POST /api/v1/capture`.
    pub fn with_capture(mut self, capture: CaptureState) -> Self {
        self.capture = Some(capture);
        self
    }

    /// Включить проверку статуса слотов в `/health/ready`.
    pub fn with_llm_slots(mut self, llm_slots: std::sync::Arc<LlmSlotHealth>) -> Self {
        self.llm_slots = llm_slots;
        self
    }

    /// Задать режим размещения для проверки деградации в `/health/ready`.
    pub fn with_tenancy_mode(mut self, mode: TenancyMode) -> Self {
        self.tenancy_mode = mode;
        self
    }

    /// Задать ключи для проверки сохранённых секретов в `/health/ready`.
    pub fn with_secret_cipher(mut self, cipher: SecretCipher) -> Self {
        self.secret_cipher = cipher;
        self
    }

    /// Считать сервис неготовым, если обновление ждёт обработки дольше `seconds`.
    pub fn with_queue_lag_limit(mut self, seconds: u32) -> Self {
        self.queue_lag_limit = Some(chrono::Duration::seconds(i64::from(seconds)));
        self
    }

    /// Включить приём Telegram webhook.
    ///
    /// Приём означает живое поколение: readiness проверяет лаг очереди, пока
    /// поколение активно.
    pub fn with_telegram(self, ingress: Ingress) -> Self {
        self.telegram.store(Some(ingress));
        self.telegram.set_active(true);
        self
    }

    /// Подключить слот приёма супервизора Telegram.
    ///
    /// Так обработчик и супервизор делят текущее поколение: смена поколения
    /// видна без пересборки роутера.
    pub fn with_telegram_slot(mut self, telegram: IngressSlot) -> Self {
        self.telegram = telegram;
        self
    }
}

/// Собрать роутер со всеми маршрутами и общими middleware.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health/live", get(health::live))
        .route("/health/ready", get(health::ready))
        .route("/metrics", get(metrics::scrape))
        .nest("/api/v1", api::router(&state))
        .route("/webhooks/telegram", post(webhook::receive))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(axum::middleware::from_fn(request_id))
        .with_state(state)
}

async fn not_found() -> ApiError {
    ApiError::not_found("Route not found")
}

async fn method_not_allowed() -> ApiError {
    ApiError::method_not_allowed("Method not allowed")
}
