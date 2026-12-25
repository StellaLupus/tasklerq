//! Фоновые воркеры: планировщик уведомлений, доменный тикер и retention.

pub mod assignment;
pub(crate) mod batch;
pub(crate) mod delivery;
pub mod digest;
pub(crate) mod digest_sync;
pub mod domain;
pub(crate) mod keys;
pub(crate) mod notice;
pub(crate) mod notice_sync;
pub(crate) mod quiet;
pub mod release;
pub mod retention;
pub mod scheduler;

/// Окно поиска прежних сообщений для замены и синхронизации: 47 часов.
///
/// Telegram даёт удалять и править сообщения в течение 48 часов; час запаса
/// учитывает очередь outbox и расхождение часов, чтобы удаление не упёрлось
/// в лимит уже после доставки нового сообщения (design 0017, решение 6;
/// design 0022, решение 1). Строки outbox при этом живут не меньше 48 часов
/// (`jobs::retention`).
pub(crate) const REPLACE_WINDOW_HOURS: i64 = 47;

/// Ошибка БД доменного слоя как ошибка sqlx; прочие варианты не возникают у
/// запросов выборки выполнений и участников. Общая для шагов синхронизации
/// уведомлений ([`notice_sync`]) и сводки ([`digest`]).
pub(crate) fn domain_db(error: crate::domain::error::DomainError) -> sqlx::Error {
    match error {
        crate::domain::error::DomainError::Database(error) => error,
        other => sqlx::Error::Protocol(other.to_string()),
    }
}
