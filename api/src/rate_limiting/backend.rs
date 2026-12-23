use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;
use tracing::{trace, warn};

use super::rate_limit_state::ActionRateLimit;

/// Pluggable storage backend for rate limiting.
///
/// The default [`InMemoryBackend`] works correctly for single-replica deployments.
/// For multi-replica setups, implement this trait against a shared store such as
/// Redis or PostgreSQL and pass it to [`super::RateLimitState::with_backend`].
///
/// # Example (Redis backend sketch)
///
/// ```rust,ignore
/// struct RedisBackend { pool: deadpool_redis::Pool }
///
/// #[async_trait]
/// impl RateLimitBackend for RedisBackend {
///     async fn check_rate_limit(&self, key: &str, limit: &ActionRateLimit, backoff_multiplier: f64) -> Result<(), Duration> {
///         // sliding window via Redis ZADD + ZREMRANGEBYSCORE + ZCARD in a Lua script
///         todo!()
///     }
/// }
/// ```
#[async_trait]
pub trait RateLimitBackend: Send + Sync {
    /// Check whether the request identified by `key` is within limits.
    ///
    /// `key` is a composite string: `"{ip}/{action}"` (e.g. `"1.2.3.4/user_create"`).
    /// Returns `Ok(())` if the request is allowed, or `Err(retry_after)` if it should
    /// be rejected. The `retry_after` duration is suitable for the `Retry-After` header.
    async fn check_rate_limit(
        &self,
        key: &str,
        limit: &ActionRateLimit,
        backoff_multiplier: f64,
    ) -> Result<(), Duration>;
}

/// Maximum penalty duration from exponential backoff (24 hours).
const MAX_BACKOFF_SECS: u64 = 86_400;

/// Per-client sliding-window state tracked by [`InMemoryBackend`].
#[derive(Debug, Clone)]
pub(super) struct ClientState {
    requests: Vec<Instant>,
    violations: u32,
    blocked_until: Option<Instant>,
    last_block_end: Option<Instant>,
}

impl ClientState {
    pub(super) fn new() -> Self {
        Self {
            requests: Vec::new(),
            violations: 0,
            blocked_until: None,
            last_block_end: None,
        }
    }

    pub(super) fn is_blocked(&self) -> Option<Duration> {
        if let Some(blocked_until) = self.blocked_until {
            let now = Instant::now();
            if now < blocked_until {
                return Some(blocked_until - now);
            }
        }
        None
    }

    fn cleanup_expired(&mut self, now: Instant, window: Duration) {
        if let Some(cutoff) = now.checked_sub(window) {
            self.requests.retain(|&t| t > cutoff);
        }
    }

    pub(super) fn record_request(
        &mut self,
        limit: &ActionRateLimit,
        backoff_multiplier: f64,
    ) -> Option<Duration> {
        let now = Instant::now();

        let max_window = limit
            .tiers
            .iter()
            .map(|t| Duration::from_secs(t.window_secs))
            .max()
            .unwrap_or(Duration::from_secs(60));

        // Clear an expired block, but only reset the violation counter once the
        // client has stayed clean for a full `max_window` after the block ended.
        if let Some(end) = self.blocked_until {
            if now >= end {
                self.blocked_until = None;
                self.last_block_end = Some(end);
            }
        }
        if let Some(last_end) = self.last_block_end {
            if now.saturating_duration_since(last_end) >= max_window {
                self.violations = 0;
                self.last_block_end = None;
            }
        }

        self.cleanup_expired(now, max_window);

        let safe_multiplier = if backoff_multiplier.is_finite() && backoff_multiplier >= 1.0 {
            backoff_multiplier
        } else {
            1.0
        };

        for tier in &limit.tiers {
            let window = Duration::from_secs(tier.window_secs);
            let count = match now.checked_sub(window) {
                Some(cutoff) => self.requests.iter().filter(|&&t| t > cutoff).count(),
                None => self.requests.len(),
            };

            if count >= tier.max_requests as usize {
                self.violations = self.violations.saturating_add(1);
                let exp = i32::try_from(self.violations.saturating_sub(1))
                    .unwrap_or(20)
                    .min(20);
                let factor = safe_multiplier.powi(exp);
                let penalty_secs = (tier.window_secs as f64 * factor)
                    .clamp(tier.window_secs as f64, MAX_BACKOFF_SECS as f64);
                let penalty = Duration::from_secs_f64(penalty_secs);
                self.blocked_until = Some(now + penalty);

                warn!(
                    tier_window_secs = tier.window_secs,
                    tier_max_requests = tier.max_requests,
                    violations = self.violations,
                    penalty_secs = penalty.as_secs(),
                    "Rate limit tier exceeded with exponential backoff"
                );

                return Some(penalty);
            }
        }

        self.requests.push(now);
        trace!(
            total_requests = self.requests.len(),
            "Request recorded within all rate limit tiers"
        );
        None
    }
}

/// In-memory rate limiting backend.
///
/// Uses a [`DashMap`] for concurrent access across Tokio tasks. All state is
/// local to the process — use a shared-store backend for multi-replica deployments.
#[derive(Debug)]
pub struct InMemoryBackend {
    clients: Arc<DashMap<String, ClientState>>,
}

impl Default for InMemoryBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryBackend {
    pub fn new() -> Self {
        Self {
            clients: Arc::new(DashMap::new()),
        }
    }

    /// Remove entries for clients that haven't made a request in the last hour
    /// and are no longer blocked. Call this periodically to bound memory usage.
    pub fn cleanup_expired_entries(&self) {
        let now = Instant::now();
        let Some(cutoff) = now.checked_sub(Duration::from_secs(3600)) else {
            return;
        };
        self.clients.retain(|_key, client| {
            if let Some(blocked_until) = client.blocked_until {
                if now < blocked_until {
                    return true;
                }
            }
            !client.requests.is_empty() && client.requests.last().is_some_and(|&t| t > cutoff)
        });
    }
}

#[async_trait]
impl RateLimitBackend for InMemoryBackend {
    async fn check_rate_limit(
        &self,
        key: &str,
        limit: &ActionRateLimit,
        backoff_multiplier: f64,
    ) -> Result<(), Duration> {
        let mut entry = self
            .clients
            .entry(key.to_string())
            .or_insert_with(ClientState::new);
        let client = entry.value_mut();

        if let Some(remaining) = client.is_blocked() {
            return Err(remaining);
        }

        if let Some(penalty) = client.record_request(limit, backoff_multiplier) {
            return Err(penalty);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rate_limiting::rate_limit_state::{ActionRateLimit, RateLimitTier};

    fn make_limit(window_secs: u64, max_requests: u32) -> ActionRateLimit {
        ActionRateLimit {
            tiers: vec![RateLimitTier {
                window_secs,
                max_requests,
            }],
        }
    }

    fn make_multi_tier(tiers: Vec<(u64, u32)>) -> ActionRateLimit {
        ActionRateLimit {
            tiers: tiers
                .into_iter()
                .map(|(w, m)| RateLimitTier {
                    window_secs: w,
                    max_requests: m,
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn test_single_tier_allows_requests_under_limit() {
        let backend = InMemoryBackend::new();
        let limit = make_limit(60, 5);
        for _ in 0..5 {
            assert!(backend
                .check_rate_limit("ip/action", &limit, 2.0)
                .await
                .is_ok());
        }
    }

    #[tokio::test]
    async fn test_single_tier_blocks_excess_requests() {
        let backend = InMemoryBackend::new();
        let limit = make_limit(60, 3);
        for _ in 0..3 {
            assert!(backend
                .check_rate_limit("ip/action", &limit, 2.0)
                .await
                .is_ok());
        }
        assert!(backend
            .check_rate_limit("ip/action", &limit, 2.0)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_multi_tier_catches_fast_burst() {
        let backend = InMemoryBackend::new();
        let limit = make_multi_tier(vec![(5, 2), (60, 100)]);
        assert!(backend
            .check_rate_limit("ip/action", &limit, 2.0)
            .await
            .is_ok());
        assert!(backend
            .check_rate_limit("ip/action", &limit, 2.0)
            .await
            .is_ok());
        assert!(backend
            .check_rate_limit("ip/action", &limit, 2.0)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_multi_tier_allows_normal_rate() {
        let backend = InMemoryBackend::new();
        let limit = make_multi_tier(vec![(5, 100), (60, 200)]);
        for _ in 0..50 {
            assert!(backend
                .check_rate_limit("ip/action", &limit, 2.0)
                .await
                .is_ok());
        }
    }

    #[tokio::test]
    async fn test_exponential_backoff_and_reset_after_clean_window() {
        let backend = InMemoryBackend::new();
        let limit = make_limit(1, 2); // 1s window, max 2

        // First violation -> violations = 1, penalty = 1s * 2^0 = 1s
        assert!(backend
            .check_rate_limit("ip/test", &limit, 2.0)
            .await
            .is_ok());
        assert!(backend
            .check_rate_limit("ip/test", &limit, 2.0)
            .await
            .is_ok());
        let first_err = backend
            .check_rate_limit("ip/test", &limit, 2.0)
            .await
            .unwrap_err();
        assert!(first_err.as_secs() <= 1);

        // Wait just past the 1s block (not yet a clean 1s window after block expiry).
        tokio::time::sleep(Duration::from_millis(1100)).await;

        // Re-offending immediately escalates backoff -> violations = 2, penalty = 1s * 2^1 = 2s.
        assert!(backend
            .check_rate_limit("ip/test", &limit, 2.0)
            .await
            .is_ok());
        assert!(backend
            .check_rate_limit("ip/test", &limit, 2.0)
            .await
            .is_ok());
        let second_err = backend
            .check_rate_limit("ip/test", &limit, 2.0)
            .await
            .unwrap_err();
        assert!(
            second_err >= Duration::from_millis(1500),
            "Repeat violation should escalate backoff penalty, got {:?}",
            second_err
        );

        // Wait for the 2s block to expire PLUS one clean 1s window (3.2s total).
        tokio::time::sleep(Duration::from_millis(3200)).await;

        // Violations have reset -> next violation is back to the base 1s penalty.
        assert!(backend
            .check_rate_limit("ip/test", &limit, 2.0)
            .await
            .is_ok());
        assert!(backend
            .check_rate_limit("ip/test", &limit, 2.0)
            .await
            .is_ok());
        let reset_err = backend
            .check_rate_limit("ip/test", &limit, 2.0)
            .await
            .unwrap_err();
        assert!(
            reset_err.as_secs() <= 1,
            "Penalty should reset to base window after a clean window, got {:?}",
            reset_err
        );
    }
}
