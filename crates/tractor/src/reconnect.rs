//! Reconnect policy (SPEC-0009 `SUP7`) — the runtime-free decision of how long to wait between
//! reconnection attempts. Exponential backoff capped at a ceiling (gRPC connection-backoff). The policy
//! is pure (no async, no runtime), so it is unit-tested without a runtime and the lean CLI could carry
//! it; the **loop** that consumes it lives in the `runtime` feature (see [`crate::provider`]).

use std::time::Duration;

/// Exponential-backoff schedule for reconnection attempts: `initial * factor^attempt`, capped at `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    /// The wait before the first retry.
    pub initial: Duration,
    /// The ceiling the backoff never exceeds.
    pub max: Duration,
    /// The per-attempt growth factor.
    pub factor: u32,
}

impl Default for ReconnectPolicy {
    /// 200ms, doubling, capped at 10s: fast to re-attach when the hub blips, gentle when it is down.
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(200),
            max: Duration::from_secs(10),
            factor: 2,
        }
    }
}

impl ReconnectPolicy {
    /// The backoff before `attempt` (0-based): `initial * factor^attempt`, saturating and capped at
    /// `max`, so a long outage settles at a steady `max` interval rather than overflowing or spinning.
    pub fn delay(&self, attempt: u32) -> Duration {
        let mult = self.factor.saturating_pow(attempt.min(32));
        self.initial.saturating_mul(mult).min(self.max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_then_caps() {
        let p = ReconnectPolicy::default();
        assert_eq!(p.delay(0), Duration::from_millis(200));
        assert_eq!(p.delay(1), Duration::from_millis(400));
        assert_eq!(p.delay(2), Duration::from_millis(800));
        assert_eq!(p.delay(5), Duration::from_millis(6400));
        // 200ms * 2^6 = 12.8s would exceed the 10s ceiling, so it caps.
        assert_eq!(p.delay(6), Duration::from_secs(10));
        assert_eq!(
            p.delay(1000),
            Duration::from_secs(10),
            "huge attempt saturates, never panics"
        );
    }

    #[test]
    fn a_custom_policy_is_honored() {
        let p = ReconnectPolicy {
            initial: Duration::from_millis(50),
            max: Duration::from_millis(500),
            factor: 3,
        };
        assert_eq!(p.delay(0), Duration::from_millis(50));
        assert_eq!(p.delay(1), Duration::from_millis(150));
        assert_eq!(p.delay(2), Duration::from_millis(450));
        assert_eq!(p.delay(3), Duration::from_millis(500), "capped");
    }
}
