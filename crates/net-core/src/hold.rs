//! Provider hold vocabulary: the deadline and kind a rate or quota refusal
//! establishes. The registry that retains holds across requests lives with
//! the HTTP transport in `bifrost-net`; these are the values it stores and
//! the values `Error::LocalHold` reports.

use std::time::{Duration, SystemTime};

use bifrost_types::RetryHint;
use tokio::time::Instant;

/// An absolute deadline resolved once from a provider response.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct HoldDeadline {
    pub instant: Instant,
    pub at: SystemTime,
}

impl HoldDeadline {
    /// Pair a reporting clock with the monotonic enforcement clock.
    #[must_use]
    pub fn new(at: SystemTime, wall_now: SystemTime, now: Instant) -> Self {
        Self {
            instant: RetryHint::At(at).deadline(wall_now, now),
            at,
        }
    }

    /// Pair an already-resolved monotonic deadline (a receipt-anchored
    /// `RetryHint::Until`) with its wall projection for reporting. The
    /// in-range instant is kept exactly, so the hold expires when the
    /// server's wait does, whatever the wall clock does meanwhile; a
    /// projection past the wall clock's range saturates at `wall_now`'s
    /// furthest representable offset rather than failing.
    #[must_use]
    pub fn from_instant(instant: Instant, wall_now: SystemTime, now: Instant) -> Self {
        let instant = instant.min(RetryHint::Until(instant).deadline(wall_now, now));
        let remaining = instant.saturating_duration_since(now);
        Self {
            instant,
            at: wall_now
                .checked_add(remaining)
                .unwrap_or_else(|| far_wall(wall_now, remaining)),
        }
    }

    #[must_use]
    pub fn remaining(self) -> Duration {
        self.instant.saturating_duration_since(Instant::now())
    }
}

/// The furthest wall time reachable from `start` toward `start + delay`.
fn far_wall(start: SystemTime, delay: Duration) -> SystemTime {
    let mut step = delay;
    let mut at = start;
    while !step.is_zero() {
        if let Some(next) = at.checked_add(step) {
            // A coarse wall clock can round a sub-tick step to zero.
            // Smaller steps cannot advance it either.
            if next == at {
                break;
            }
            at = next;
        } else {
            step /= 2;
        }
    }
    at
}

/// Provider classification belonging to the winning deadline.
/// This restricted set deliberately excludes generic server errors: only rate
/// and quota refusals establish timed holds. Using ServerErrorKind directly
/// would admit Unavailable and Error without defined hold or tie semantics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HoldKind {
    RateLimited,
    QuotaExhausted,
}

impl HoldKind {
    #[must_use]
    pub fn server_cause(self, retry_hint: bifrost_types::RetryHint) -> bifrost_types::ServerCause {
        match self {
            Self::RateLimited => bifrost_types::ServerCause::RateLimited {
                throttle: Default::default(),
                retry_hint: Some(retry_hint),
            },
            Self::QuotaExhausted => bifrost_types::ServerCause::QuotaExhausted {
                throttle: Default::default(),
                retry_hint: Some(retry_hint),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Held {
    pub deadline: HoldDeadline,
    pub kind: HoldKind,
}

impl Held {
    /// A hold of `kind` lasting until `deadline`.
    #[must_use]
    pub fn new(deadline: HoldDeadline, kind: HoldKind) -> Self {
        Self { deadline, kind }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn wall_hold_preserves_the_date_even_when_its_wait_overflows() {
        let wall = SystemTime::UNIX_EPOCH;
        let at = wall + Duration::from_secs(253_402_300_799); // End of year 9999.
        let now = Instant::now();
        let ordinary = HoldDeadline::new(at, wall, now);
        assert_eq!(ordinary.instant - now, at.duration_since(wall).unwrap());

        // Move the supplied monotonic sample so even this valid date
        // overflows, independently of the platform's SystemTime range.
        let late = crate::time_limit::clock_edge(now) - Duration::from_secs(60);
        let held = HoldDeadline::new(at, wall, late);
        assert_eq!(held.at, at);
        assert!(held.instant > late);
        assert!(
            held.instant
                .checked_add(Duration::from_millis(101))
                .is_some()
        );
        assert!(futures::poll!(Box::pin(tokio::time::sleep_until(held.instant))).is_pending());
    }

    #[tokio::test(start_paused = true)]
    async fn even_a_representable_last_instant_needs_room_for_the_timer() {
        let now = Instant::now();
        let edge = crate::time_limit::clock_edge(now);
        let wall = SystemTime::UNIX_EPOCH;
        let held = HoldDeadline::from_instant(edge, wall, now);
        assert_eq!(
            RetryHint::until_from(now, edge - now),
            RetryHint::Until(held.instant)
        );
        for hint in [
            RetryHint::Until(edge),
            RetryHint::After(edge - now),
            RetryHint::After(Duration::MAX),
        ] {
            assert_eq!(hint.deadline(wall, now), held.instant);
            assert_eq!(hint.remaining(wall, now), held.remaining());
        }
        assert!(held.instant.checked_add(Duration::from_secs(1)).is_some());
    }
}
