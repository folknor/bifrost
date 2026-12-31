//! What a server's clock was observed to read against the local one.

use std::time::{Duration, SystemTime};

use jiff::SignedDuration;
use tokio::time::Instant;

/// How far a server clock is from the local clock: server minus local, as the
/// closed interval one or more observations left possible. Positive means the
/// server is ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClockOffset {
    earliest: SignedDuration,
    latest: SignedDuration,
}

impl ClockOffset {
    /// `None` if the bounds are reversed.
    #[must_use]
    pub fn new(earliest: SignedDuration, latest: SignedDuration) -> Option<Self> {
        (earliest <= latest).then_some(Self { earliest, latest })
    }

    #[must_use]
    pub const fn earliest(self) -> SignedDuration {
        self.earliest
    }

    #[must_use]
    pub const fn latest(self) -> SignedDuration {
        self.latest
    }

    /// The middle of the interval, for display.
    #[must_use]
    pub fn midpoint(self) -> SignedDuration {
        // Two i64 seconds fields expressed in nanoseconds fit in i128.
        // Divide once so two odd bounds keep their shared nanosecond.
        SignedDuration::from_nanos_i128((self.earliest.as_nanos() + self.latest.as_nanos()) / 2)
    }

    /// Whether both intervals can describe one clock, allowing `slack`
    /// between them.
    #[must_use]
    pub fn agrees_with(self, other: Self, slack: Duration) -> bool {
        let slack = SignedDuration::try_from(slack).unwrap_or(SignedDuration::MAX);
        self.earliest <= other.latest.saturating_add(slack)
            && other.earliest <= self.latest.saturating_add(slack)
    }

    /// Whether the whole interval is at most `bound` from zero.
    #[must_use]
    pub fn is_within(self, bound: Duration) -> bool {
        let bound = SignedDuration::try_from(bound).unwrap_or(SignedDuration::MAX);
        self.earliest >= -bound && self.latest <= bound
    }
}

/// The server a clock reading came from: a normalized origin, with its port
/// only if that is not the scheme's default.
///
/// The host can identify a self-hosted user or an organization, so `Debug`
/// hides it: a `Warning` printed to a log must not reveal more than its
/// diagnostic text allows.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClockSource(String);

impl ClockSource {
    #[must_use]
    pub fn new(origin: impl Into<String>) -> Self {
        Self(origin.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ClockSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClockSource([redacted])")
    }
}

/// One observation of a server clock.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServerClockReading {
    pub source: ClockSource,
    pub offset: ClockOffset,
    /// When the observation was made, on both local clocks. Neither alone
    /// tells its age: the monotonic clock can stop while the machine sleeps,
    /// and the wall clock can be set.
    pub received: Instant,
    pub received_wall: SystemTime,
}

impl ServerClockReading {
    #[must_use]
    pub fn new(
        source: ClockSource,
        offset: ClockOffset,
        received: Instant,
        received_wall: SystemTime,
    ) -> Self {
        Self {
            source,
            offset,
            received,
            received_wall,
        }
    }

    /// Time since the observation, by whichever local clock says more.
    #[must_use]
    pub fn age(&self, now: Instant, now_wall: SystemTime) -> Duration {
        let monotonic = now.saturating_duration_since(self.received);
        let wall = now_wall
            .duration_since(self.received_wall)
            .unwrap_or_default();
        monotonic.max(wall)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offset(earliest: i64, latest: i64) -> ClockOffset {
        ClockOffset::new(
            SignedDuration::from_secs(earliest),
            SignedDuration::from_secs(latest),
        )
        .expect("ordered bounds")
    }

    #[test]
    fn an_offset_is_judged_by_its_whole_interval() {
        let minute = Duration::from_secs(60);
        assert!(offset(-60, 60).is_within(minute));
        assert!(!offset(-61, 0).is_within(minute));
        assert!(!offset(0, 61).is_within(minute));
        assert_eq!(offset(-10, 20).midpoint(), SignedDuration::from_secs(5));
        assert!(ClockOffset::new(SignedDuration::MAX, SignedDuration::MIN).is_none());
    }

    #[test]
    fn a_point_interval_is_its_own_midpoint() {
        for point in [
            SignedDuration::from_nanos(1),
            SignedDuration::MIN,
            SignedDuration::MAX,
        ] {
            let interval = ClockOffset::new(point, point).expect("equal bounds");
            assert_eq!(interval.midpoint(), point);
        }
    }

    #[test]
    fn agreement_allows_the_slack_in_both_directions() {
        let slack = Duration::from_secs(5);
        assert!(offset(0, 2).agrees_with(offset(7, 9), slack));
        assert!(offset(7, 9).agrees_with(offset(0, 2), slack));
        assert!(!offset(0, 2).agrees_with(offset(8, 9), slack));
        assert!(!offset(8, 9).agrees_with(offset(0, 2), slack));
    }

    #[test]
    fn age_is_the_longer_of_both_clocks() {
        let at = Instant::now();
        let wall = SystemTime::now();
        let reading =
            ServerClockReading::new(ClockSource::new("https://x.test"), offset(0, 1), at, wall);
        let (short, long) = (Duration::from_secs(1), Duration::from_secs(9));
        assert_eq!(reading.age(at + short, wall + long), long);
        assert_eq!(reading.age(at + long, wall + short), long);
        assert_eq!(reading.age(at + long, wall - long), long);
    }

    #[test]
    fn a_printed_reading_hides_the_host() {
        let reading = ServerClockReading::new(
            ClockSource::new("https://mail.example.test"),
            offset(0, 1),
            Instant::now(),
            SystemTime::now(),
        );
        assert!(!format!("{reading:?}").contains("example"));
    }
}
