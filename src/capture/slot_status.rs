//! Статус проверки слота LLM.
//!
//! Статус вычисляется сравнением отпечатка действующей конфигурации слота,
//! контракта и smoke-набора с отпечатком, сохранённым командой `capture-eval`
//! ([`super::slot_check::fingerprint`]). Он не блокирует работу: попадает в лог
//! при старте, в метрику `llm_slot_verified{slot}` и в предупреждения
//! `/health/ready`.
//!
//! Readiness не опрашивает `llm_slot_checks` на каждый запрос: вычисленный
//! статус кешируется на [`CACHE_TTL`]. Кеш привязан к версии снимка LLM: после
//! смены настроек он недействителен независимо от срока, иначе readiness до
//! минуты показывал бы статус прежней модели. Ошибка чтения базы при старте —
//! только предупреждение, а в readiness используется прежний кеш той же версии.

use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;

use super::eval::TitleMatch;
use super::prompt;
use super::slot_check::{self, BUILTIN_SET};
use crate::config::SlotConfig;
use crate::llm::{FALLBACK_SLOT, LlmHandle, LlmSnapshot, PRIMARY_SLOT};
use crate::metrics;
use crate::storage::repositories::llm_slot_checks::{self, StoredCheck};
use crate::storage::repositories::llm_slot_settings;

/// Как долго readiness использует вычисленный статус слотов.
pub const CACHE_TTL: Duration = Duration::minutes(1);

/// Статус проверки слота smoke-набором.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotStatus {
    /// Результата проверки нет.
    Unverified,
    /// Отпечаток действующей конфигурации отличается от сохранённого.
    Stale,
    /// Отпечаток совпадает, пройдены все фразы.
    Passed,
    /// Отпечаток совпадает, пройдены не все фразы.
    Failed {
        /// Сколько фраз пройдено.
        passed: usize,
        /// Сколько фраз всего.
        total: usize,
    },
}

impl SlotStatus {
    /// Слот прошёл проверку; только этот статус даёт метрику `1`.
    pub fn is_passed(self) -> bool {
        matches!(self, Self::Passed)
    }

    /// Короткий код для журнала: без пользовательских данных.
    pub fn code(self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::Stale => "stale",
            Self::Passed => "passed",
            Self::Failed { .. } => "failed",
        }
    }
}

/// Статус одного настроенного слота.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotStatusReport {
    /// Имя слота: `primary` или `fallback`.
    pub slot: &'static str,
    /// Статус проверки.
    pub status: SlotStatus,
    /// Стандарт сохранённой проверки; `None`, если проверки нет.
    pub titles: Option<TitleMatch>,
}

/// Статус слота по сохранённой проверке и действующему стандарту.
///
/// Нет строки — «не проверен»; отпечаток отличается — «устарел»; отпечаток
/// совпадает, и пройдены все фразы — «прошёл»; иначе — «не прошёл» с числом
/// пройденных. Набор с нулём фраз не считается пройденным. Стандарт берётся из
/// настроек слота, а не из сохранённой проверки: иначе сравнение отпечатков
/// всегда совпадало бы по режиму и смена стандарта осталась бы незамеченной.
pub fn status(
    slot: &SlotConfig,
    check: Option<&StoredCheck>,
    contract_hash: &str,
    set_hash: &str,
    titles: TitleMatch,
) -> SlotStatus {
    let Some(check) = check else {
        return SlotStatus::Unverified;
    };
    let current = slot_check::fingerprint(slot, contract_hash, set_hash, titles);
    if check.fingerprint != current.value {
        return SlotStatus::Stale;
    }

    let passed = usize::try_from(check.passed).unwrap_or(0);
    let total = usize::try_from(check.total).unwrap_or(0);
    if total > 0 && passed == total {
        SlotStatus::Passed
    } else {
        SlotStatus::Failed { passed, total }
    }
}

/// Стандарт из сохранённого значения; неизвестное не подменяется молча.
///
/// Ограничение таблицы и `TitleMatch` не дают другого значения, но строка из
/// будущей версии или сторонней записи не должна выдавать себя за `strict` без
/// следа в журнале.
fn known_standard(slot: &'static str, stored: &str) -> TitleMatch {
    match TitleMatch::from_code(stored) {
        Some(titles) => titles,
        None => {
            tracing::warn!(
                slot,
                titles = stored,
                "unknown llm slot title standard; treating it as strict"
            );
            TitleMatch::Strict
        }
    }
}

/// Состояние проверки слотов для старта и readiness.
pub struct LlmSlotHealth {
    llm: LlmHandle,
    contract_hash: String,
    set_hash: String,
    cache: Mutex<Option<CachedStatuses>>,
}

struct SlotEntry {
    name: &'static str,
    config: SlotConfig,
}

struct CachedStatuses {
    version: u64,
    at: DateTime<Utc>,
    statuses: Vec<SlotStatusReport>,
}

impl LlmSlotHealth {
    /// Собрать состояние поверх снимка LLM.
    ///
    /// Слоты и их отпечатки берутся из текущего снимка, поэтому появившийся в
    /// консоли слот виден readiness. Снимок без цепочки или без основного слота
    /// не даёт ни статусов, ни предупреждений: предупреждать не о чем.
    pub fn new(llm: LlmHandle) -> Self {
        Self {
            llm,
            contract_hash: prompt::contract_hash(),
            set_hash: slot_check::set_hash(BUILTIN_SET),
            cache: Mutex::new(None),
        }
    }

    /// Предохранители всех настроенных слотов разомкнуты.
    ///
    /// `retry_after` не меняет состояние предохранителя, в отличие от `allow`:
    /// проверка readiness не должна сбрасывать паузу перед новой попыткой.
    pub fn all_breakers_open(&self, now: DateTime<Utc>) -> bool {
        let snapshot = self.llm.load();
        let Some(chain) = snapshot.chain() else {
            return false;
        };
        let mut configured = false;
        for slot in [Some(chain.primary()), chain.fallback()]
            .into_iter()
            .flatten()
        {
            configured = true;
            if slot.breaker().retry_after(now).is_none() {
                return false;
            }
        }
        configured
    }

    /// Сбросить кеш статусов.
    ///
    /// Нужен после ручного прогона `capture-eval` в том же процессе и тестам,
    /// которые проверяют срок кеша без реального ожидания минуты.
    pub fn invalidate(&self) {
        *self.lock_cache() = None;
    }

    /// Выставить метрику «не проверен» для всех настроенных слотов.
    ///
    /// Нужен, когда базу прочитать нельзя: без значения серия
    /// `llm_slot_verified{slot}` не появляется вовсе, и алерт `== 0` молчит.
    pub fn mark_unverified(&self) {
        let slots = self.slots();
        for entry in &slots {
            metrics::llm_slot_verified(entry.name, false);
        }
        self.drop_absent_slot_metrics(&slots);
    }

    /// Статусы для readiness: из кеша, если он моложе [`CACHE_TTL`] и посчитан
    /// для текущей версии снимка.
    ///
    /// Ошибка чтения базы не делает readiness неуспешным: возвращается прежний
    /// кеш той же версии снимка, а без него все слоты считаются
    /// непроверенными. Кеш другой версии действующим не считается: его статусы
    /// относятся к прежним слотам. Ошибка пишется в журнал без адресов и
    /// токенов.
    pub async fn statuses(&self, pool: &PgPool, now: DateTime<Utc>) -> Vec<SlotStatusReport> {
        if let Some(cached) = self.cached(now) {
            return cached;
        }

        match self.refresh(pool, now).await {
            Ok(statuses) => statuses,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "could not read llm slot check status; keeping the previous one"
                );
                let version = self.llm.load().version();
                let mut cache = self.lock_cache();
                if let Some(cached) = cache.as_mut().filter(|cached| cached.version == version) {
                    // Прежний статус ещё годен, но без сдвига отметки readiness
                    // опрашивал бы базу на каждом запросе, пока она не поднимется.
                    cached.at = now;
                    return cached.statuses.clone();
                }
                drop(cache);
                self.mark_unverified();
                self.unverified()
            }
        }
    }

    /// Перечитать статусы из базы, обновить метрику и кеш.
    pub async fn refresh(
        &self,
        pool: &PgPool,
        now: DateTime<Utc>,
    ) -> Result<Vec<SlotStatusReport>, sqlx::Error> {
        let snapshot = self.llm.load();
        let version = snapshot.version();
        let slots = slots_from(&snapshot);
        if slots.is_empty() {
            // Слотов нет: серия прежнего слота не должна остаться в `/metrics`
            // с прежним значением — иначе алерт `== 0` горит по несуществующему
            // слоту.
            self.drop_absent_slot_metrics(&slots);
            return Ok(Vec::new());
        }
        let mut conn = pool.acquire().await?;
        let mut statuses = Vec::with_capacity(slots.len());
        for entry in &slots {
            let stored = llm_slot_settings::titles(&mut conn, entry.name).await?;
            let titles = known_standard(entry.name, &stored);
            let check = llm_slot_checks::latest(&mut conn, entry.name).await?;
            statuses.push(SlotStatusReport {
                slot: entry.name,
                status: status(
                    &entry.config,
                    check.as_ref(),
                    &self.contract_hash,
                    &self.set_hash,
                    titles,
                ),
                titles: check
                    .as_ref()
                    .map(|check| known_standard(entry.name, &check.titles)),
            });
        }
        drop(conn);

        for report in &statuses {
            metrics::llm_slot_verified(report.slot, report.status.is_passed());
        }
        self.drop_absent_slot_metrics(&slots);
        *self.lock_cache() = Some(CachedStatuses {
            version,
            at: now,
            statuses: statuses.clone(),
        });
        Ok(statuses)
    }

    /// Убрать из метрики серии слотов, которых нет в текущем снимке.
    fn drop_absent_slot_metrics(&self, present: &[SlotEntry]) {
        for name in [PRIMARY_SLOT, FALLBACK_SLOT] {
            if !present.iter().any(|entry| entry.name == name) {
                metrics::llm_slot_verified_remove(name);
            }
        }
    }

    fn slots(&self) -> Vec<SlotEntry> {
        slots_from(&self.llm.load())
    }

    fn cached(&self, now: DateTime<Utc>) -> Option<Vec<SlotStatusReport>> {
        let version = self.llm.load().version();
        let cache = self.lock_cache();
        let cached = cache.as_ref()?;
        (cached.version == version && now - cached.at < CACHE_TTL).then(|| cached.statuses.clone())
    }

    fn unverified(&self) -> Vec<SlotStatusReport> {
        self.slots()
            .iter()
            .map(|entry| SlotStatusReport {
                slot: entry.name,
                status: SlotStatus::Unverified,
                titles: None,
            })
            .collect()
    }

    fn lock_cache(&self) -> std::sync::MutexGuard<'_, Option<CachedStatuses>> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Настроенные слоты текущего снимка.
///
/// Без цепочки слотов нет: даже настроенный, но неиспользуемый слот не должен
/// попадать в readiness. При ошибке сборки цепочки тоже нечего проверять.
fn slots_from(snapshot: &LlmSnapshot) -> Vec<SlotEntry> {
    let Some(chain) = snapshot.chain() else {
        return Vec::new();
    };
    let Some(primary) = snapshot.effective().primary().config() else {
        return Vec::new();
    };
    let mut slots = vec![SlotEntry {
        name: PRIMARY_SLOT,
        config: primary.clone(),
    }];
    if chain.fallback().is_some()
        && let Some(fallback) = snapshot.effective().fallback().config()
    {
        slots.push(SlotEntry {
            name: FALLBACK_SLOT,
            config: fallback.clone(),
        });
    }
    slots
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::Map;

    use super::*;
    use crate::config::SecretString;

    const CONTRACT: &str = "contract-hash";
    const SET: &str = "set-hash";

    fn slot() -> SlotConfig {
        SlotConfig {
            url: "https://api.example.test/v1".parse().expect("url"),
            model: "vendor/model".to_owned(),
            token: Some(SecretString::new("slot-token")),
            timeout: Duration::from_secs(10),
            extra: Map::new(),
        }
    }

    fn passed_check(slot: &SlotConfig, contract: &str, titles: TitleMatch) -> StoredCheck {
        let fingerprint = slot_check::fingerprint(slot, contract, SET, titles);
        StoredCheck {
            fingerprint: fingerprint.value,
            passed: 22,
            total: 22,
            titles: titles.as_str().to_owned(),
        }
    }

    #[test]
    fn no_saved_check_is_unverified() {
        assert_eq!(
            status(&slot(), None, CONTRACT, SET, TitleMatch::Strict),
            SlotStatus::Unverified
        );
    }

    #[test]
    fn a_model_change_makes_the_status_stale() {
        let stored = passed_check(&slot(), CONTRACT, TitleMatch::Strict);
        let mut changed = slot();
        changed.model = "vendor/other".to_owned();

        assert_eq!(
            status(&changed, Some(&stored), CONTRACT, SET, TitleMatch::Strict),
            SlotStatus::Stale
        );
    }

    #[test]
    fn a_token_or_credentials_change_keeps_the_passed_status() {
        let stored = passed_check(&slot(), CONTRACT, TitleMatch::Strict);
        let mut changed = slot();
        changed.token = Some(SecretString::new("another-token"));

        assert_eq!(
            status(&changed, Some(&stored), CONTRACT, SET, TitleMatch::Strict),
            SlotStatus::Passed
        );

        changed.token = None;
        assert_eq!(
            status(&changed, Some(&stored), CONTRACT, SET, TitleMatch::Strict),
            SlotStatus::Passed
        );

        changed.url = "https://user:secret@api.example.test/v1#frag"
            .parse()
            .expect("url");
        assert_eq!(
            status(&changed, Some(&stored), CONTRACT, SET, TitleMatch::Strict),
            SlotStatus::Passed
        );
    }

    #[test]
    fn route_query_or_extra_json_change_makes_the_status_stale() {
        let stored = passed_check(&slot(), CONTRACT, TitleMatch::Strict);

        let mut other_scheme = slot();
        other_scheme.url = "http://api.example.test/v1".parse().expect("url");
        assert_eq!(
            status(
                &other_scheme,
                Some(&stored),
                CONTRACT,
                SET,
                TitleMatch::Strict
            ),
            SlotStatus::Stale,
            "scheme change"
        );

        let mut other_path = slot();
        other_path.url = "https://api.example.test/v2".parse().expect("url");
        assert_eq!(
            status(
                &other_path,
                Some(&stored),
                CONTRACT,
                SET,
                TitleMatch::Strict
            ),
            SlotStatus::Stale,
            "path change"
        );

        let mut other_query = slot();
        other_query.url = "https://api.example.test/v1?api-version=2"
            .parse()
            .expect("url");
        assert_eq!(
            status(
                &other_query,
                Some(&stored),
                CONTRACT,
                SET,
                TitleMatch::Strict
            ),
            SlotStatus::Stale,
            "query change"
        );

        let mut other_extra = slot();
        other_extra
            .extra
            .insert("reasoning".to_owned(), serde_json::json!({"effort": "low"}));
        assert_eq!(
            status(
                &other_extra,
                Some(&stored),
                CONTRACT,
                SET,
                TitleMatch::Strict
            ),
            SlotStatus::Stale,
            "extra_json change"
        );
    }

    #[test]
    fn a_legacy_check_with_host_keeps_titles_and_becomes_stale() {
        use serde::Serialize;
        use sha2::{Digest, Sha256};

        #[derive(Serialize)]
        struct LegacyFingerprintParts<'a> {
            kind: &'a str,
            model: &'a str,
            host: &'a str,
            contract_hash: &'a str,
            set_hash: &'a str,
            timeout_ms: u64,
            titles: &'a str,
        }

        for (titles_code, expected_titles) in [
            ("strict", TitleMatch::Strict),
            ("normalized", TitleMatch::Normalized),
        ] {
            let legacy_parts = LegacyFingerprintParts {
                kind: "openai",
                model: "vendor/model",
                host: "api.example.test",
                contract_hash: CONTRACT,
                set_hash: SET,
                timeout_ms: 10_000,
                titles: titles_code,
            };
            let legacy_bytes = serde_json::to_vec(&legacy_parts).expect("legacy parts");
            let legacy_fp: String = Sha256::digest(&legacy_bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let legacy_json = serde_json::to_value(&legacy_parts).expect("legacy json");
            let stored = StoredCheck {
                fingerprint: legacy_fp,
                passed: 22,
                total: 22,
                titles: legacy_json["titles"]
                    .as_str()
                    .unwrap_or("strict")
                    .to_owned(),
            };

            assert_eq!(known_standard("primary", &stored.titles), expected_titles);
            assert_eq!(
                status(&slot(), Some(&stored), CONTRACT, SET, expected_titles),
                SlotStatus::Stale,
                "legacy host-based check must become stale for {titles_code}"
            );
        }
    }

    #[test]
    fn a_new_contract_makes_the_status_stale() {
        let stored = passed_check(&slot(), CONTRACT, TitleMatch::Strict);

        assert_eq!(
            status(
                &slot(),
                Some(&stored),
                "another-contract",
                SET,
                TitleMatch::Strict
            ),
            SlotStatus::Stale
        );
    }

    #[test]
    fn a_new_set_makes_the_status_stale() {
        let stored = passed_check(&slot(), CONTRACT, TitleMatch::Strict);

        assert_eq!(
            status(
                &slot(),
                Some(&stored),
                CONTRACT,
                "another-set",
                TitleMatch::Strict
            ),
            SlotStatus::Stale
        );
    }

    #[test]
    fn the_saved_standard_must_match_the_slot_standard() {
        let stored = passed_check(&slot(), CONTRACT, TitleMatch::Normalized);

        assert_eq!(
            status(
                &slot(),
                Some(&stored),
                CONTRACT,
                SET,
                TitleMatch::Normalized
            ),
            SlotStatus::Passed
        );
        assert_eq!(
            status(&slot(), Some(&stored), CONTRACT, SET, TitleMatch::Strict),
            SlotStatus::Stale,
            "a normalized check must not pass as strict"
        );
    }

    #[test]
    fn the_saved_standard_is_read_from_the_check() {
        let stored = passed_check(&slot(), CONTRACT, TitleMatch::Normalized);

        assert_eq!(
            TitleMatch::from_code(&stored.titles),
            Some(TitleMatch::Normalized)
        );
        assert_eq!(TitleMatch::from_code("legacy"), None);
    }

    #[test]
    fn an_unknown_standard_falls_back_to_strict_with_a_warning() {
        assert_eq!(known_standard("primary", "strict"), TitleMatch::Strict);
        assert_eq!(
            known_standard("primary", "normalized"),
            TitleMatch::Normalized
        );
        assert_eq!(known_standard("primary", "loose"), TitleMatch::Strict);
    }

    #[test]
    fn a_failed_check_reports_the_passed_count() {
        let stored = StoredCheck {
            fingerprint: slot_check::fingerprint(&slot(), CONTRACT, SET, TitleMatch::Strict).value,
            passed: 17,
            total: 22,
            titles: "strict".to_owned(),
        };

        assert_eq!(
            status(&slot(), Some(&stored), CONTRACT, SET, TitleMatch::Strict),
            SlotStatus::Failed {
                passed: 17,
                total: 22
            }
        );
        assert!(
            !SlotStatus::Failed {
                passed: 17,
                total: 22
            }
            .is_passed()
        );
    }

    #[test]
    fn an_empty_set_never_passes() {
        let stored = StoredCheck {
            fingerprint: slot_check::fingerprint(&slot(), CONTRACT, SET, TitleMatch::Strict).value,
            passed: 0,
            total: 0,
            titles: "strict".to_owned(),
        };

        assert_eq!(
            status(&slot(), Some(&stored), CONTRACT, SET, TitleMatch::Strict),
            SlotStatus::Failed {
                passed: 0,
                total: 0
            }
        );
    }

    #[test]
    fn only_a_passed_status_is_verified() {
        assert!(SlotStatus::Passed.is_passed());
        assert!(!SlotStatus::Unverified.is_passed());
        assert!(!SlotStatus::Stale.is_passed());
    }
}
