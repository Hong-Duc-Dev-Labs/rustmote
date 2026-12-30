//! Pure viewer auto-reconnect policy: attempt sequencing and exponential
//! backoff with a cap, plus the human-readable status string the sidebar
//! renders. No I/O and no Tokio here so the policy is trivially unit-testable
//! and the controller (`app.rs`) stays the only place that touches the wire.

use std::time::Duration;

/// First retry delay: 1 s.
pub const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// Retry delay cap: 15 s. Sequence is 1s, 2s, 4s, 8s, then 15s for every
/// further attempt.
pub const MAX_BACKOFF: Duration = Duration::from_secs(15);

/// Immutable-until-advanced reconnect state machine, owned by exactly one
/// reconnect loop. `Clone` keeps the policy trivially inspectable in tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    /// 1-based attempt number of the next scheduled retry; 0 = not reconnecting.
    attempt: u32,
    base: Duration,
    cap: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl ReconnectPolicy {
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(INITIAL_BACKOFF, MAX_BACKOFF)
    }

    /// Custom limits (used by tests to exercise the cap without sleeping).
    #[must_use]
    pub fn with_limits(base: Duration, cap: Duration) -> Self {
        debug_assert!(base > Duration::ZERO, "base backoff must be positive");
        debug_assert!(cap >= base, "cap must not be below the base");
        Self {
            attempt: 0,
            base,
            cap,
        }
    }

    /// 1-based attempt number of the next scheduled retry (0 when reset).
    #[must_use]
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Delay for the upcoming retry, then advance the counter.
    pub fn next_delay(&mut self) -> Duration {
        self.attempt = self.attempt.saturating_add(1);
        Self::delay_for(self.attempt, self.base, self.cap)
    }

    /// Pure, side-effect-free delay for a given 1-based attempt:
    /// `base * 2^(attempt-1)`, capped at `cap`. Overflow-safe.
    #[must_use]
    pub fn delay_for(attempt: u32, base: Duration, cap: Duration) -> Duration {
        if attempt == 0 {
            return base;
        }
        let shift = (attempt - 1).min(20); // 2^20 is far beyond any sane cap.
        let mult = 1u64 << shift;
        let base_ms = base.as_millis().max(1) as u64;
        let cap_ms = cap.as_millis().max(1) as u64;
        Duration::from_millis(base_ms.saturating_mul(mult).min(cap_ms))
    }

    /// Reset the sequence (after a successful connection, so the next loss
    /// starts over at the 1 s base rather than resuming a stale backoff).
    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// Human-readable pending-reconnect status shown in the sidebar, e.g.
/// `Reconnecting in 4s (attempt 3)…`.
#[must_use]
pub fn reconnect_status(attempt: u32, delay: Duration) -> String {
    format!("Reconnecting in {}s (attempt {attempt})…", delay.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_is_exponential_then_capped() {
        let mut policy = ReconnectPolicy::new();
        let delays: Vec<Duration> = (0..7).map(|_| policy.next_delay()).collect();
        assert_eq!(
            delays,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
                Duration::from_secs(15),
                Duration::from_secs(15),
                Duration::from_secs(15),
            ]
        );
    }

    #[test]
    fn attempt_number_tracks_sequence() {
        let mut policy = ReconnectPolicy::new();
        assert_eq!(policy.attempt(), 0);
        policy.next_delay();
        assert_eq!(policy.attempt(), 1);
        policy.next_delay();
        assert_eq!(policy.attempt(), 2);
        policy.next_delay();
        assert_eq!(policy.attempt(), 3);
    }

    #[test]
    fn reset_starts_over_at_base() {
        let mut policy = ReconnectPolicy::new();
        let mut first = policy.next_delay();
        let mut second = policy.next_delay();
        assert_ne!(first, second);
        policy.reset();
        first = policy.next_delay();
        second = policy.next_delay();
        assert_eq!(first, Duration::from_secs(1));
        assert_eq!(second, Duration::from_secs(2));
    }

    #[test]
    fn cap_clamps_custom_limits() {
        let mut policy = ReconnectPolicy::with_limits(Duration::from_secs(1), Duration::from_secs(3));
        let delays: Vec<Duration> = (0..4).map(|_| policy.next_delay()).collect();
        assert_eq!(
            delays,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(3),
                Duration::from_secs(3),
            ]
        );
    }

    #[test]
    fn delay_for_is_overflow_safe() {
        // A huge attempt number must not panic or overflow; it clamps to the cap.
        assert_eq!(
            ReconnectPolicy::delay_for(u32::MAX, Duration::from_secs(1), Duration::from_secs(15)),
            Duration::from_secs(15)
        );
    }

    #[test]
    fn status_string_names_attempt_and_delay() {
        assert_eq!(
            reconnect_status(3, Duration::from_secs(4)),
            "Reconnecting in 4s (attempt 3)…"
        );
        assert_eq!(
            reconnect_status(1, Duration::from_secs(1)),
            "Reconnecting in 1s (attempt 1)…"
        );
    }
}
