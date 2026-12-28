//! The longest wait a caller's duration can ask of a Tokio clock.
//!
//! A consumer may set `Duration::MAX` to mean "no timeout", or compute an
//! absurd value by accident. `Instant::now() + timeout` panics on it.
//! `checked_add` alone would not do, and neither would
//! `tokio::time::timeout`, which uses it: Tokio rounds a deadline up to a
//! whole millisecond and panics if only that overflows. `tokio::time::sleep`
//! limits its duration in the same way as [`bounded`].
//!
//! Limit a setting once, where the consumer's value enters, and let every
//! deadline and timer behind it use the limited value. A limit on what
//! remains of a budget would start over with every look at the clock.
//!
//! This is for timeouts a consumer chooses. A server's instruction to wait
//! must not be shortened, so retry hints and holds do not use it.

use std::time::Duration;

/// The longest timeout counted against a Tokio clock, about 30 years.
pub const LONGEST: Duration = Duration::from_secs(86_400 * 365 * 30);

/// `timeout`, or [`LONGEST`] if that is shorter.
#[must_use]
pub fn bounded(timeout: Duration) -> Duration {
    timeout.min(LONGEST)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn a_bounded_timeout_can_be_added_and_timed() {
        assert_eq!(LONGEST.as_secs() / (86_400 * 365), 30);
        // Representable, but too late for Tokio to round up.
        let last = bifrost_types::RetryHint::until_from(Instant::now(), Duration::MAX)
            .min_delay(std::time::SystemTime::now());
        assert!(Instant::now().checked_add(last).is_some());
        for timeout in [LONGEST * 3, last, Duration::MAX] {
            let timeout = bounded(timeout);
            assert_eq!(timeout, LONGEST);
            // The timer is registered, and the work wins.
            let work = || tokio::time::sleep(Duration::from_secs(1));
            tokio::time::timeout(timeout, work()).await.unwrap();
            tokio::time::timeout_at(Instant::now() + timeout, work())
                .await
                .unwrap();
        }
        assert_eq!(bounded(Duration::from_secs(5)), Duration::from_secs(5));
    }
}
