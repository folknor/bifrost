use super::*;

use crate::delivery::ChangeDelivery;
use crate::test_common::StubAccount;
use bifrost_types::{CursorScope, SyncEvent};

const THRESHOLD: Duration = Duration::from_secs(300);
const A: &str = "https://a.test";
const B: &str = "https://b.test";
const C: &str = "https://c.test";

/// Both local clocks at the same distance from a common origin.
#[derive(Clone, Copy)]
struct Origin(Instant, SystemTime);

impl Origin {
    fn new() -> Self {
        Self(Instant::now(), SystemTime::now())
    }

    fn now(self, seconds: u64) -> Now {
        let passed = Duration::from_secs(seconds);
        Now(self.0 + passed, self.1 + passed)
    }

    /// Taken at `seconds`, of a server `offset` seconds ahead.
    fn reading(self, source: &str, seconds: u64, offset: i64) -> ServerClockReading {
        let Now(at, wall) = self.now(seconds);
        ServerClockReading::new(
            ClockSource::new(source),
            ClockOffset::new(
                SignedDuration::from_secs(offset - 1),
                SignedDuration::from_secs(offset + 1),
            )
            .expect("ordered bounds"),
            at,
            wall,
        )
    }
}

struct Bench {
    origin: Origin,
    judge: Judge,
}

impl Bench {
    fn new() -> Self {
        Self {
            origin: Origin::new(),
            judge: Judge::new(THRESHOLD),
        }
    }

    fn see(&mut self, source: &str, seconds: u64, offset: i64) -> &mut Self {
        let reading = self.origin.reading(source, seconds, offset);
        self.judge.observe(reading, self.origin.now(seconds));
        self
    }

    /// `n` for healthy, `s` for skewed, `?` for unknown, in server order.
    fn states(&self) -> String {
        let health = self.judge.health();
        assert_eq!(health.any_skewed(), {
            health
                .servers
                .iter()
                .any(|s| matches!(s.state, ClockState::Skewed { .. }))
        });
        health
            .servers
            .iter()
            .map(|server| match server.state {
                ClockState::Unknown => '?',
                ClockState::Healthy { .. } => 'n',
                ClockState::Skewed { .. } => 's',
            })
            .collect()
    }

    /// The servers and offsets of the warnings a consumer gets now.
    fn warned(&mut self) -> Vec<(String, i64)> {
        let mut warned = Vec::new();
        self.judge.announce(|warning| {
            let WarningKind::ClockSkew { source, offset } = warning.kind else {
                panic!("unexpected warning");
            };
            warned.push((source.as_str().to_owned(), offset.midpoint().as_secs()));
            true
        });
        warned
    }
}

#[test]
fn a_skew_needs_a_second_reading_a_minute_later() {
    let mut bench = Bench::new();
    // Every reading supports the first one; none may replace it.
    for at in [0, 20, 40, 59] {
        bench.see(A, at, 600);
        assert_eq!(bench.states(), "?");
    }
    bench.see(A, 60, 600);
    assert_eq!(bench.states(), "s");
    assert_eq!(bench.warned(), [(A.to_owned(), 600)]);
    assert!(bench.warned().is_empty());

    // One reading ends it.
    bench.see(A, 61, 0);
    assert_eq!(bench.states(), "n");
}

#[test]
fn only_a_steady_offset_confirms() {
    // A replayed date: the offset falls by the time in between.
    let mut frozen = Bench::new();
    frozen.see(A, 0, 3600).see(A, 90, 3510).see(A, 180, 3420);
    assert_eq!(frozen.states(), "?");

    // The same, with the local clock set back by just that time.
    let mut stepped = Bench::new();
    stepped.see(A, 0, 3600);
    let mut replay = stepped.origin.reading(A, 90, 3600);
    replay.received_wall -= Duration::from_secs(90);
    let now = Now(replay.received, replay.received_wall);
    stepped.judge.observe(replay, now);
    assert_eq!(stepped.states(), "?");

    let mut contradicted = Bench::new();
    contradicted.see(A, 0, 600).see(A, 30, 0).see(A, 61, 600);
    assert_eq!(contradicted.states(), "n");
}

#[test]
fn a_reading_that_straddles_the_threshold_decides_nothing() {
    let mut bench = Bench::new();
    bench.see(A, 0, 300);
    assert_eq!(bench.states(), "?");
    bench.see(A, 1, 0).see(A, 90, 300).see(A, 180, 300);
    assert_eq!(bench.states(), "n");
}

#[test]
fn one_wrong_local_clock_is_one_warning() {
    let mut bench = Bench::new();
    bench.see(A, 0, 600).see(B, 0, 602).see(C, 0, 609);
    bench.see(A, 60, 600).see(B, 60, 602).see(C, 60, 609);
    assert_eq!(bench.states(), "sss");
    // C agrees with B, but nobody told the user about B.
    assert_eq!(
        bench.warned(),
        [(A.to_owned(), 600), (C.to_owned(), 609)],
        "a covered server must not cover another"
    );
}

#[test]
fn servers_that_disagree_are_each_reported() {
    let mut bench = Bench::new();
    bench.see(A, 0, 600).see(B, 0, -600);
    bench.see(A, 60, 600).see(B, 60, -600);
    assert_eq!(bench.warned(), [(A.to_owned(), 600), (B.to_owned(), -600)]);
}

#[test]
fn a_warning_repeats_only_for_a_new_incident() {
    let mut bench = Bench::new();
    bench.see(A, 0, 600).see(A, 60, 600);
    assert_eq!(bench.warned().len(), 1);

    // Healthy, but not by enough to call it over.
    bench.see(A, 100, 200).see(A, 200, 600).see(A, 260, 600);
    assert_eq!(bench.states(), "s");
    assert!(bench.warned().is_empty());

    // Further off in the same direction.
    bench.see(A, 300, 9000).see(A, 360, 9000);
    assert!(bench.warned().is_empty());

    // Read rarely: the verdict lapses, the incident does not.
    bench.judge.expire(bench.origin.now(5000));
    assert_eq!(bench.states(), "?");
    bench.see(A, 5000, 9000).see(A, 5060, 9000);
    assert_eq!(bench.states(), "s");
    assert!(bench.warned().is_empty());

    // The correction overshot, and the user was told the opposite.
    bench.see(A, 5100, -600).see(A, 5160, -600);
    assert_eq!(bench.warned(), [(A.to_owned(), -600)]);

    bench.see(A, 5200, 0).see(A, 5300, -600).see(A, 5360, -600);
    assert_eq!(bench.warned(), [(A.to_owned(), -600)]);
}

/// A's old warning said "ahead"; once A is behind and B's warning covers
/// that, A's old one covers nobody.
#[test]
fn a_covered_reversal_retires_the_old_warning() {
    let mut bench = Bench::new();
    bench.see(A, 0, 600).see(B, 0, -600);
    bench.see(A, 60, 600).see(B, 60, -600);
    assert_eq!(bench.warned().len(), 2);
    bench.see(A, 100, -600).see(A, 160, -600);
    assert!(bench.warned().is_empty());
    bench.see(C, 200, 600).see(C, 260, 600);
    assert_eq!(bench.warned(), [(C.to_owned(), 600)]);
}

#[test]
fn a_refused_warning_stays_due() {
    let mut bench = Bench::new();
    bench.see(A, 0, 600).see(A, 60, 600);
    bench.judge.announce(|_| false);
    assert_eq!(bench.warned().len(), 1);

    let mut corrected = Bench::new();
    corrected.see(A, 0, 600).see(A, 60, 600);
    corrected.judge.announce(|_| false);
    corrected.see(A, 70, 0);
    assert!(corrected.warned().is_empty());
}

#[test]
fn a_replacement_account_reports_only_the_servers_it_uses() {
    let mut bench = Bench::new();
    bench.see(A, 0, 600).see(B, 0, 600);
    bench.judge.reinstalled();
    bench.see(B, 60, 600);
    assert_eq!(bench.states(), "s", "the first reading still counts");
    assert_eq!(bench.warned(), [(B.to_owned(), 600)]);
    // Its stream begins with a reading already judged.
    bench.see(A, 0, 600);
    assert_eq!(bench.states(), "?s");
}

#[test]
fn a_verdict_lapses_by_whichever_local_clock_ran_on() {
    let mut bench = Bench::new();
    bench.see(A, 0, 0);
    let Now(at, wall) = bench.origin.now(1);
    bench.judge.expire(Now(at, wall + EXPIRY));
    assert_eq!(bench.states(), "?");
}

#[test]
fn durations_are_spoken_in_a_readable_unit() {
    for (seconds, spoken_as) in [
        (90, "90 seconds"),
        (480, "8 minutes"),
        (3600, "60 minutes"),
        (7200, "2 hours"),
        (260_000, "3 days"),
    ] {
        assert_eq!(spoken(Duration::from_secs(seconds)), spoken_as);
    }
}

async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

/// The verdict is reached before anyone subscribes, as it is when the
/// account's own open produced the readings; the warning waits. A swap that
/// the generation watch has not announced yet already silences the old
/// account.
#[tokio::test(start_paused = true)]
async fn the_worker_holds_a_warning_for_a_reader_and_follows_the_swap() {
    type Readings = tokio::sync::broadcast::Sender<ServerClockReading>;
    fn incarnation(generation: u64) -> (Readings, Incarnation) {
        let (readings, _) = tokio::sync::broadcast::channel(8);
        let mut account = StubAccount::new(vec![CursorScope::Account]);
        account.lanes.lifecycle.server_clocks = Some(readings.clone());
        let generation = AccountGeneration::for_test(generation);
        (readings, Incarnation::new(Arc::new(account), generation))
    }

    let origin = Origin::new();
    let (first, installed) = incarnation(0);
    let current = Arc::new(ArcSwap::from_pointee(installed));
    let (generation_tx, generation) = watch::channel(AccountGeneration::for_test(0));
    let delivery = Arc::new(ChangeDelivery::with_ring_capacity(8));
    let mut observer = delivery.observe();
    let subscriber_notify = Arc::new(Notify::new());
    let shutdown = CancellationToken::new();
    let (health_tx, health) = watch::channel(ClockHealth::default());
    let worker = tokio::spawn(
        ClockWorker {
            current: Arc::clone(&current),
            generation,
            delivery: Arc::clone(&delivery),
            subscriber_notify: Arc::clone(&subscriber_notify),
            shutdown: shutdown.clone(),
            health: health_tx,
            skew_warn: THRESHOLD,
        }
        .run(),
    );
    settle().await;

    first.send(origin.reading(A, 0, 600)).expect("subscribed");
    first.send(origin.reading(A, 60, 600)).expect("subscribed");
    settle().await;
    assert!(health.borrow().any_skewed());
    assert!(
        observer.try_recv().is_err(),
        "an observer alone is no reader"
    );

    let control = crate::delivery::tests::lag_test_control();
    let mut reader = delivery.subscribe(control);
    subscriber_notify.notify_waiters();
    settle().await;
    let mut skew = || {
        let event = reader.try_recv().ok()?;
        let SyncEvent::Warning(warning) = event.event.as_ref() else {
            panic!("only warnings were sent");
        };
        let WarningKind::ClockSkew { source, .. } = &warning.kind else {
            panic!("unexpected warning {warning:?}");
        };
        assert!(!warning.message.as_str().contains("a.test"));
        Some(source.as_str().to_owned())
    };
    assert_eq!(skew().as_deref(), Some(A));
    assert!(observer.try_recv().is_ok());

    // B is confirmed skewed by the replaced account only.
    first.send(origin.reading(B, 0, -600)).expect("subscribed");
    settle().await;
    let (second, replacement) = incarnation(1);
    current.store(Arc::new(replacement));
    first.send(origin.reading(B, 60, -600)).expect("subscribed");
    settle().await;
    assert_eq!(skew(), None);
    assert!(health.borrow().servers.is_empty());

    generation_tx.send_replace(AccountGeneration::for_test(1));
    settle().await;
    second.send(origin.reading(B, 61, -600)).expect("resumed");
    settle().await;
    assert_eq!(skew().as_deref(), Some(B));

    shutdown.cancel();
    worker.await.expect("worker ends");
}
