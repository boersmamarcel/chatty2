//! Pre-invocation credit guard with cached balance checking.
//!
//! The [`CreditGuard`] decides whether one call to a paid module may run:
//! inside the publisher's free tier (from the registry), or on a positive
//! credit balance. It caches the balance for a configurable TTL and applies
//! optimistic local deductions to avoid round-trips on every call. A paid
//! call whose credits cannot be established is refused: an unreachable
//! registry or an expired sign-in must not make a paid module free.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use crate::client::HiveRegistryClient;
use crate::error::ClientError;

/// Why a paid call was refused.
#[derive(Debug, Clone)]
pub enum CreditRefusal {
    /// The free tier is spent and the balance is not positive.
    Insufficient(InsufficientFunds),
    /// The balance could not be read (signed out, sign-in expired, registry
    /// unreachable).
    Unverified { module_name: String, reason: String },
}

impl std::fmt::Display for CreditRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Insufficient(funds) => funds.fmt(f),
            Self::Unverified {
                module_name,
                reason,
            } => write!(
                f,
                "Cannot verify credits for paid module '{module_name}' ({reason}); \
                 sign in to Hive in chatty and try again"
            ),
        }
    }
}

impl std::error::Error for CreditRefusal {}

/// Error returned when a user has insufficient credits.
#[derive(Debug, Clone)]
pub struct InsufficientFunds {
    pub balance_tokens: i64,
    pub module_name: String,
}

impl std::fmt::Display for InsufficientFunds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Insufficient credits ({} tokens) for module '{}'",
            self.balance_tokens, self.module_name
        )
    }
}

impl std::error::Error for InsufficientFunds {}

/// How an admitted paid call is paid for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// One of the publisher's free calls.
    FreeTier,
    /// The user's credit balance.
    Credits,
}

/// One module's free tier as this process counts it: the allowance and
/// the calls used, the registry's count when it answered plus every free
/// call admitted here since (those may not be reported yet).
struct FreeTier {
    allowance: i64,
    used: i64,
}

struct CachedBalance {
    balance_tokens: i64,
    fetched_at: Instant,
}

/// Pre-invocation credit guard.
///
/// Caches the user's token balance and applies optimistic local deductions
/// to minimize network round-trips. Automatically refreshes the cache when
/// the TTL expires.
pub struct CreditGuard {
    client: Arc<HiveRegistryClient>,
    cache: Mutex<Option<CachedBalance>>,
    free_tiers: Mutex<HashMap<String, FreeTier>>,
    /// Modules whose tier could not be read, and when: not asked again
    /// until `retry_pause` has passed.
    failed_reads: Mutex<HashMap<String, Instant>>,
    retry_pause: Duration,
    ttl: Duration,
}

impl CreditGuard {
    /// Create a new guard with the given client and cache TTL.
    pub fn new(client: Arc<HiveRegistryClient>, ttl: Duration) -> Self {
        Self {
            client,
            cache: Mutex::new(None),
            free_tiers: Mutex::new(HashMap::new()),
            failed_reads: Mutex::new(HashMap::new()),
            retry_pause: Duration::from_secs(30),
            ttl,
        }
    }

    /// Create a guard with the default 30-second TTL.
    pub fn with_default_ttl(client: Arc<HiveRegistryClient>) -> Self {
        Self::new(client, Duration::from_secs(30))
    }

    /// Admit one call to the paid module `module_name`, or refuse it.
    ///
    /// A call inside the publisher's free tier (`free_tier_calls` from the
    /// registry, counted against the user's recorded calls) is admitted
    /// whatever the balance; after that the balance must be positive. A
    /// balance that cannot be read refuses the call (fail closed).
    pub async fn admit(&self, module_name: &str) -> Result<Admission, CreditRefusal> {
        if self.take_free_call(module_name).await {
            return Ok(Admission::FreeTier);
        }
        let balance = self
            .get_balance()
            .await
            .map_err(|e| CreditRefusal::Unverified {
                module_name: module_name.to_string(),
                reason: e.to_string(),
            })?;
        if balance <= 0 {
            return Err(CreditRefusal::Insufficient(InsufficientFunds {
                balance_tokens: balance,
                module_name: module_name.to_string(),
            }));
        }
        Ok(Admission::Credits)
    }

    /// Spend one of `module_name`'s free calls, if any is left. An answer
    /// of the registry (a number of free calls, or none) is kept per guard;
    /// when the registry cannot answer (a failed request) this call has no
    /// free call, nothing is kept, and the registry is not asked again for
    /// this module until `retry_pause` has passed.
    async fn take_free_call(&self, module_name: &str) -> bool {
        let mut tiers = self.free_tiers.lock().await;
        if !tiers.contains_key(module_name) {
            {
                let failed = self.failed_reads.lock().await;
                if let Some(at) = failed.get(module_name)
                    && at.elapsed() < self.retry_pause
                {
                    return false;
                }
            }
            match self.read_free_tier(module_name).await {
                Some(tier) => {
                    self.failed_reads.lock().await.remove(module_name);
                    tiers.insert(module_name.to_string(), tier);
                }
                None => {
                    self.failed_reads
                        .lock()
                        .await
                        .insert(module_name.to_string(), Instant::now());
                    return false;
                }
            }
        }
        let tier = tiers
            .get_mut(module_name)
            .expect("inserted above when missing");
        if tier.used < tier.allowance {
            tier.used += 1;
            true
        } else {
            false
        }
    }

    /// `Some` when the registry answered (including "no free calls" and a
    /// 404 for the price); `None` on any other error.
    async fn read_free_tier(&self, module_name: &str) -> Option<FreeTier> {
        let none = FreeTier {
            allowance: 0,
            used: 0,
        };
        let allowance = match self.client.get_module_pricing(module_name).await {
            Ok(pricing) => i64::from(pricing.free_tier_calls.max(0)),
            Err(ClientError::NotFound(_)) => return Some(none),
            Err(_) => return None,
        };
        if allowance == 0 {
            return Some(none);
        }
        match self.client.get_my_modules_usage().await {
            Ok(usage) => Some(FreeTier {
                allowance,
                used: usage
                    .items
                    .iter()
                    .filter(|m| m.module_name == module_name)
                    .map(|m| m.total_invocations)
                    .sum(),
            }),
            Err(_) => None,
        }
    }

    /// Force refresh the cached balance from the server.
    pub async fn refresh(&self) -> Result<i64, ClientError> {
        let credit_balance = self.client.get_credit_balance().await?;
        let balance = credit_balance.balance_tokens;
        let mut cache = self.cache.lock().await;
        *cache = Some(CachedBalance {
            balance_tokens: balance,
            fetched_at: Instant::now(),
        });
        Ok(balance)
    }

    /// Get the current balance, using cache if still valid.
    async fn get_balance(&self) -> Result<i64, ClientError> {
        {
            let cache = self.cache.lock().await;
            if let Some(ref cached) = *cache
                && cached.fetched_at.elapsed() < self.ttl
            {
                return Ok(cached.balance_tokens);
            }
        }
        self.refresh().await
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    /// A paid call whose balance cannot be read (here: signed out, so the
    /// registry answers 401) is refused, not let through: an expired
    /// sign-in must not make a paid module free (AGE-837).
    #[tokio::test]
    async fn a_paid_call_whose_balance_cannot_be_read_is_refused() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/credits/balance"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let guard = CreditGuard::with_default_ttl(Arc::new(HiveRegistryClient::new(server.uri())));
        let refusal = guard.admit("iban-check").await.unwrap_err();
        assert!(
            matches!(refusal, CreditRefusal::Unverified { .. }),
            "{refusal:?}"
        );
        assert!(refusal.to_string().contains("sign in to Hive"), "{refusal}");
    }

    fn pricing(free: i32) -> serde_json::Value {
        serde_json::json!({
            "module_name": "m", "price_per_call": "1", "free_tier_calls": free,
            "updated_at": "2026-01-01T00:00:00Z"
        })
    }

    async fn credits_mock(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/api/credits/balance"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"balance_tokens": 0, "updated_at": "2026-01-01T00:00:00Z"}),
            ))
            .mount(server)
            .await;
    }

    /// A failed price request is not kept: the call is not free, and after
    /// the pause the registry is asked again (AGE-3522).
    #[tokio::test]
    async fn a_failed_price_read_is_not_kept() {
        let server = MockServer::start().await;
        credits_mock(&server).await;
        Mock::given(method("GET"))
            .and(path("/api/modules/m/pricing"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/modules/m/pricing"))
            .respond_with(ResponseTemplate::new(200).set_body_json(pricing(5)))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/usage/me/modules"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": []})),
            )
            .mount(&server)
            .await;
        let mut guard =
            CreditGuard::with_default_ttl(Arc::new(HiveRegistryClient::new(server.uri())));
        guard.retry_pause = Duration::ZERO;
        assert!(guard.admit("m").await.is_err(), "first call is not free");
        assert_eq!(guard.admit("m").await.unwrap(), Admission::FreeTier);
    }

    /// After a failed read the registry is not asked again within the pause.
    #[tokio::test]
    async fn a_failed_price_read_is_not_repeated_within_the_pause() {
        let server = MockServer::start().await;
        credits_mock(&server).await;
        Mock::given(method("GET"))
            .and(path("/api/modules/m/pricing"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;
        let guard = CreditGuard::with_default_ttl(Arc::new(HiveRegistryClient::new(server.uri())));
        assert!(guard.admit("m").await.is_err());
        assert!(guard.admit("m").await.is_err());
    }

    /// Zero free calls, and a 404 for the price, are answers: asked once.
    #[tokio::test]
    async fn zero_free_calls_and_a_missing_price_are_kept() {
        let server = MockServer::start().await;
        credits_mock(&server).await;
        Mock::given(method("GET"))
            .and(path("/api/modules/m/pricing"))
            .respond_with(ResponseTemplate::new(200).set_body_json(pricing(0)))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/modules/n/pricing"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let mut guard =
            CreditGuard::with_default_ttl(Arc::new(HiveRegistryClient::new(server.uri())));
        guard.retry_pause = Duration::ZERO;
        for name in ["m", "n"] {
            for _ in 0..2 {
                assert!(guard.admit(name).await.is_err());
            }
        }
    }
}
