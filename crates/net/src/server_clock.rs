//! Server clock readings, taken from the `Date` of answers the account gets
//! anyway. No request is ever sent only to read the time.
//!
//! This module measures; it holds no threshold and no opinion on which clock
//! is wrong. `reference/net/observability.md` ("Server clock readings") has
//! the eligibility rule and its reasons.

use std::time::{Duration, SystemTime};

use bifrost_types::{AccountStream, ClockOffset, ClockSource, ServerClockReading};
use http::header::{AGE, DATE, HeaderMap};
use jiff::SignedDuration;
use tokio::sync::watch;
use tokio::time::Instant;

/// `Date` has whole seconds and RFC 9110 names no rounding rule.
const DATE_RESOLUTION: SignedDuration = SignedDuration::from_secs(1);

/// The server stamped the answer at some unknown moment of the exchange, so a
/// longer exchange says less. Past this it says too little to replace a
/// tighter reading.
const LONGEST_EXCHANGE: Duration = Duration::from_secs(10);

/// One moment on both local clocks.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalInstant {
    pub(crate) monotonic: Instant,
    pub(crate) wall: SystemTime,
}

impl LocalInstant {
    pub(crate) fn now() -> Self {
        Self {
            monotonic: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    /// The longer of both clocks' answers: the monotonic clock can stop while
    /// the machine sleeps, and a backward step shortens the wall clock's.
    fn since(self, earlier: Self) -> Duration {
        let wall = self.wall.duration_since(earlier.wall).unwrap_or_default();
        self.monotonic
            .saturating_duration_since(earlier.monotonic)
            .max(wall)
    }
}

/// The newest reading of each server an account talks to, for late
/// subscribers. Each entry has the revision it was stored under.
pub(crate) struct ServerClocks(watch::Sender<Vec<(u64, ServerClockReading)>>);

impl ServerClocks {
    pub(crate) fn new() -> Self {
        Self(watch::channel(Vec::new()).0)
    }

    /// Take a reading from an answer to a request that carried credentials.
    pub(crate) fn observe(
        &self,
        url: &url::Url,
        headers: &HeaderMap,
        sent: LocalInstant,
        received: LocalInstant,
    ) {
        if url.scheme() != "https" {
            return;
        }
        let Some(offset) = offset(headers, sent, received) else {
            return;
        };
        let reading = ServerClockReading::new(
            ClockSource::new(url.origin().ascii_serialization()),
            offset,
            received.monotonic,
            received.wall,
        );
        self.0.send_if_modified(|kept| {
            let known = kept.iter().position(|(_, r)| r.source == reading.source);
            // Concurrent requests finish in any order.
            if known.is_some_and(|at| kept[at].1.received > reading.received) {
                return false;
            }
            let revision = kept.iter().map(|(revision, _)| *revision).max();
            let entry = (revision.unwrap_or_default() + 1, reading);
            match known {
                Some(at) => kept[at] = entry,
                None => kept.push(entry),
            }
            true
        });
    }

    /// The retained readings, then newer ones, in the order they were stored.
    pub(crate) fn subscribe(&self) -> AccountStream<ServerClockReading> {
        Box::pin(futures::stream::unfold(
            (self.0.subscribe(), 0),
            |(mut readings, seen)| async move {
                loop {
                    let next = readings
                        .borrow_and_update()
                        .iter()
                        .filter(|(revision, _)| *revision > seen)
                        .min_by_key(|(revision, _)| *revision)
                        .cloned();
                    if let Some((revision, reading)) = next {
                        return Some((reading, (readings, revision)));
                    }
                    readings.changed().await.ok()?;
                }
            },
        ))
    }
}

fn offset(headers: &HeaderMap, sent: LocalInstant, received: LocalInstant) -> Option<ClockOffset> {
    // Only a cache adds `Age`, and its `Date` is from another exchange.
    if headers.contains_key(AGE) {
        return None;
    }
    let mut dates = headers.get_all(DATE).iter();
    let (date, None) = (dates.next()?, dates.next()) else {
        return None;
    };
    let date = httpdate::parse_http_date(date.to_str().ok()?).ok()?;
    let elapsed = received.since(sent);
    if elapsed > LONGEST_EXCHANGE {
        return None;
    }
    // Anchored on the receipt alone, so that a clock step during the exchange
    // widens the interval and cannot reverse it.
    let at_receipt = SignedDuration::system_until(received.wall, date).ok()?;
    let elapsed = SignedDuration::try_from(elapsed).ok()?;
    ClockOffset::new(
        at_receipt.checked_sub(DATE_RESOLUTION)?,
        at_receipt
            .checked_add(DATE_RESOLUTION)?
            .checked_add(elapsed)?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{FutureExt, StreamExt};
    use http::HeaderValue;

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds)
    }

    fn dated(date: SystemTime) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let date = HeaderValue::from_str(&httpdate::fmt_http_date(date)).unwrap();
        headers.insert(DATE, date);
        headers
    }

    fn local(origin: Instant, monotonic: u64, wall: u64) -> LocalInstant {
        LocalInstant {
            monotonic: origin + Duration::from_secs(monotonic),
            wall: at(wall),
        }
    }

    fn seconds(offset: ClockOffset) -> (i64, i64) {
        (offset.earliest().as_secs(), offset.latest().as_secs())
    }

    /// The server is 600s ahead when the request leaves, and stamps its
    /// answer at that moment.
    #[test]
    fn a_clock_step_or_a_sleep_inside_the_exchange_widens_the_interval() {
        let start = Instant::now();
        let sent = local(start, 0, 100);
        for (received, true_offset) in [
            // Four ordinary seconds.
            (local(start, 4, 104), 600),
            // The local clock was set back 3s meanwhile.
            (local(start, 4, 101), 603),
            // The machine slept through four of five seconds.
            (local(start, 1, 105), 600),
        ] {
            let offset = offset(&dated(at(700)), sent, received).expect("a reading");
            let (earliest, latest) = seconds(offset);
            assert!(
                earliest <= true_offset && true_offset <= latest,
                "{earliest}..{latest} misses {true_offset}"
            );
        }
    }

    #[test]
    fn only_one_uncached_date_of_a_short_exchange_is_a_reading() {
        let start = Instant::now();
        let (sent, received) = (local(start, 0, 0), local(start, 1, 1));
        assert!(offset(&dated(at(1)), sent, received).is_some());
        assert!(offset(&HeaderMap::new(), sent, received).is_none());

        let mut cached = dated(at(1));
        cached.insert(AGE, HeaderValue::from_static("0"));
        assert!(offset(&cached, sent, received).is_none());

        let mut twice = dated(at(1));
        twice.append(DATE, twice[DATE].clone());
        assert!(offset(&twice, sent, received).is_none());

        let mut garbled = HeaderMap::new();
        garbled.insert(DATE, HeaderValue::from_static("yesterday"));
        assert!(offset(&garbled, sent, received).is_none());

        assert!(offset(&dated(at(1)), sent, local(start, 11, 11)).is_none());
        assert!(offset(&dated(at(1)), sent, local(start, 1, 11)).is_none());
    }

    #[test]
    fn a_late_subscriber_gets_each_servers_newest_reading() {
        let clocks = ServerClocks::new();
        let start = Instant::now();
        let observe = |url: &str, moment: u64| {
            let moment = local(start, moment, moment);
            clocks.observe(&url.parse().unwrap(), &dated(at(0)), moment, moment);
        };
        observe("https://a.test/x", 1);
        observe("https://a.test/y", 3);
        observe("https://b.test:8443/", 2);
        // An answer that arrived before the retained one.
        observe("https://a.test/z", 2);
        observe("http://plain.test/", 9);

        let mut readings = clocks.subscribe();
        let mut next = || {
            let reading = readings.next().now_or_never()??;
            let at = reading.received.duration_since(start).as_secs();
            Some((reading.source.as_str().to_owned(), at))
        };
        assert_eq!(next(), Some(("https://a.test".to_owned(), 3)));
        assert_eq!(next(), Some(("https://b.test:8443".to_owned(), 2)));
        assert_eq!(next(), None);
        observe("https://a.test/", 4);
        assert_eq!(next(), Some(("https://a.test".to_owned(), 4)));
        assert_eq!(next(), None);
    }
}
