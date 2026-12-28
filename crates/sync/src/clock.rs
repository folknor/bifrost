//! Whether the account's servers and this machine agree about the time.
//!
//! `Judge` holds the policy and no I/O; `ClockWorker` feeds it the account's
//! readings and delivers what it decides. The contract is
//! `reference/sync/clock.md`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use arc_swap::ArcSwap;
use bifrost_types::{
    AccountStream, ClockOffset, ClockSource, DiagnosticText, ServerClockReading, Warning,
    WarningKind,
};
use futures::StreamExt;
use jiff::SignedDuration;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::types::{AccountGeneration, Incarnation};

/// Two readings this far apart must agree before a clock is called skewed.
/// The laptop that just woke gets that long to correct its own clock, and an
/// answer replayed with a fixed date cannot pass: its apparent offset moves
/// by the time in between.
const CONFIRM_AFTER: Duration = Duration::from_secs(60);
/// What two readings of one clock may differ by beyond their own uncertainty,
/// such as the spread between the frontends of one service.
const SLACK: Duration = Duration::from_secs(5);
/// A statement about a clock nobody read for this long is no longer made.
const EXPIRY: Duration = Duration::from_secs(60 * 60);
/// How often expiry and a warning that found no taker are looked at when no
/// other event arrives.
const SWEEP: Duration = Duration::from_secs(60);

/// What is known about the clocks of the servers an account uses. Read
/// through `SyncEngine::clock_health`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ClockHealth {
    /// Ordered by server. A server that has not answered the current
    /// connection yet is absent.
    pub servers: Vec<ServerClockHealth>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServerClockHealth {
    pub source: ClockSource,
    pub state: ClockState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClockState {
    /// No usable reading in the last hour, or a deviation not yet confirmed.
    Unknown,
    /// Within `ClockConfig::skew_warn` of the local clock.
    Healthy { offset: ClockOffset },
    /// Further than that. Either clock can be the wrong one; several servers
    /// skewed alike suggest the local one.
    Skewed { offset: ClockOffset },
}

impl ClockHealth {
    #[must_use]
    pub fn any_skewed(&self) -> bool {
        self.servers
            .iter()
            .any(|server| matches!(server.state, ClockState::Skewed { .. }))
    }
}

/// Both local clocks at one moment.
#[derive(Clone, Copy)]
struct Now(Instant, SystemTime);

impl Now {
    fn sample() -> Self {
        Self(Instant::now(), SystemTime::now())
    }

    fn expired(self, reading: &ServerClockReading) -> bool {
        reading.age(self.0, self.1) > EXPIRY
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Finding {
    Healthy,
    Ahead,
    Behind,
}

struct Verdict {
    finding: Finding,
    /// As first established. Later readings that agree refresh `seen` only,
    /// so consumers are not woken for the jitter of every response.
    offset: ClockOffset,
    seen: ServerClockReading,
}

/// A warning a consumer received. It stands in for every source that has the
/// same skew, since one wrong local clock shows in every server.
struct Announced {
    direction: Finding,
    /// Set only on the source the delivered warning was about. A source that
    /// was covered by another's warning must not cover a third, or the
    /// offsets could drift arbitrarily far from what the user was told.
    delivered: Option<ClockOffset>,
}

#[derive(Default)]
struct Source {
    /// The installed account reported a reading of it.
    member: bool,
    last: Option<Instant>,
    verdict: Option<Verdict>,
    candidate: Option<(Finding, ServerClockReading)>,
    /// Outlives the verdict's expiry, so that a server read rarely is not a
    /// new incident each time.
    announced: Option<Announced>,
}

impl Source {
    fn expire(&mut self, now: Now) {
        self.verdict.take_if(|verdict| now.expired(&verdict.seen));
        self.candidate.take_if(|(_, reading)| now.expired(reading));
    }

    /// The direction it is currently skewed in.
    fn skew(&self) -> Option<(Finding, ClockOffset)> {
        self.verdict
            .as_ref()
            .filter(|verdict| verdict.finding != Finding::Healthy)
            .map(|verdict| (verdict.finding, verdict.offset))
    }

    fn observe(&mut self, reading: ServerClockReading, threshold: Duration) {
        let Some(finding) = classify(reading.offset, threshold) else {
            return;
        };
        if finding == Finding::Healthy && reading.offset.is_within(threshold / 2) {
            self.announced = None;
        }
        if let Some(verdict) = &mut self.verdict
            && verdict.finding == finding
            && verdict.offset.agrees_with(reading.offset, SLACK)
        {
            verdict.seen = reading;
            self.candidate = None;
            return;
        }
        let established = finding == Finding::Healthy
            || match &self.candidate {
                Some((direction, first)) if *direction == finding && confirms(first, &reading) => {
                    if reading.received.saturating_duration_since(first.received) < CONFIRM_AFTER {
                        return;
                    }
                    true
                }
                _ => false,
            };
        if !established {
            self.candidate = Some((finding, reading));
            return;
        }
        self.candidate = None;
        // The warning told the user the opposite. It is over, whether or not
        // another source's warning turns out to cover the new direction.
        if finding != Finding::Healthy {
            self.announced
                .take_if(|announced| announced.direction != finding);
        }
        self.verdict = Some(Verdict {
            finding,
            offset: reading.offset,
            seen: reading,
        });
    }
}

/// `None` if the reading is compatible with both sides of the threshold.
fn classify(offset: ClockOffset, threshold: Duration) -> Option<Finding> {
    let bound = SignedDuration::try_from(threshold).unwrap_or(SignedDuration::MAX);
    if offset.earliest() > bound {
        Some(Finding::Ahead)
    } else if offset.latest() < -bound {
        Some(Finding::Behind)
    } else {
        offset.is_within(threshold).then_some(Finding::Healthy)
    }
}

/// Whether the later reading supports the earlier one. The local clock must
/// have run undisturbed between them: setting it back by the time that passed
/// would make a replayed date look like a second, agreeing one.
fn confirms(first: &ServerClockReading, later: &ServerClockReading) -> bool {
    let monotonic = later.received.saturating_duration_since(first.received);
    let undisturbed = later
        .received_wall
        .duration_since(first.received_wall)
        .is_ok_and(|wall| wall.abs_diff(monotonic) <= SLACK);
    undisturbed && first.offset.agrees_with(later.offset, SLACK)
}

struct Judge {
    threshold: Duration,
    sources: BTreeMap<ClockSource, Source>,
}

impl Judge {
    fn new(threshold: Duration) -> Self {
        Self {
            threshold,
            sources: BTreeMap::new(),
        }
    }

    /// Another account instance was installed. What was learned about each
    /// clock stays true, but only the servers the new instance uses concern
    /// the user.
    fn reinstalled(&mut self) {
        for source in self.sources.values_mut() {
            source.member = false;
        }
    }

    fn observe(&mut self, reading: ServerClockReading, now: Now) {
        let source = self.sources.entry(reading.source.clone()).or_default();
        source.member = true;
        source.expire(now);
        // A new subscription repeats what the last one said, and the legs of
        // a composed account can report one server out of order. Neither is
        // new evidence.
        if source.last.is_some_and(|last| last >= reading.received) {
            return;
        }
        source.last = Some(reading.received);
        if !now.expired(&reading) {
            source.observe(reading, self.threshold);
        }
    }

    fn expire(&mut self, now: Now) {
        for source in self.sources.values_mut() {
            source.expire(now);
        }
    }

    fn health(&self) -> ClockHealth {
        let servers = self.sources.iter().filter(|(_, source)| source.member);
        ClockHealth {
            servers: servers
                .map(|(name, source)| ServerClockHealth {
                    source: name.clone(),
                    state: match &source.verdict {
                        None => ClockState::Unknown,
                        Some(verdict) if verdict.finding == Finding::Healthy => {
                            ClockState::Healthy {
                                offset: verdict.offset,
                            }
                        }
                        Some(verdict) => ClockState::Skewed {
                            offset: verdict.offset,
                        },
                    },
                })
                .collect(),
        }
    }

    /// Offer every skew the user was not told about, one at a time so that a
    /// delivered warning covers the sources that share its skew. Stops at the
    /// first refusal; the rest stays due.
    fn announce(&mut self, mut offer: impl FnMut(Warning) -> bool) {
        let due: Vec<_> = self
            .sources
            .iter()
            .filter(|(_, source)| source.member && source.announced.is_none())
            .filter_map(|(name, source)| Some((name.clone(), source.skew()?)))
            .collect();
        for (name, (direction, offset)) in due {
            let covered = self.sources.values().any(|other| {
                other.member
                    && other.skew().is_some_and(|(theirs, _)| theirs == direction)
                    && other
                        .announced
                        .as_ref()
                        .and_then(|announced| announced.delivered)
                        .is_some_and(|told| told.agrees_with(offset, SLACK))
            });
            if !covered && !offer(warning(&name, offset)) {
                return;
            }
            if let Some(source) = self.sources.get_mut(&name) {
                source.announced = Some(Announced {
                    direction,
                    delivered: (!covered).then_some(offset),
                });
            }
        }
    }
}

fn warning(source: &ClockSource, offset: ClockOffset) -> Warning {
    let middle = offset.midpoint();
    let side = if middle.is_negative() {
        "behind"
    } else {
        "ahead of"
    };
    Warning::user_safe(
        WarningKind::ClockSkew {
            source: source.clone(),
            offset,
        },
        format!(
            "This account's server has a clock about {} {side} the clock of this computer.",
            spoken(middle.unsigned_abs())
        ),
    )
    .with_next_action(DiagnosticText::user_safe(
        "Check the date, time and time zone of this computer. If they are right, \
         the server's clock is wrong.",
    ))
    .with_protocol_detail(DiagnosticText::support_only(format!(
        "server {}, offset {} to {}",
        source.as_str(),
        offset.earliest(),
        offset.latest()
    )))
}

/// In the largest unit that leaves at least two of it.
fn spoken(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let (size, unit) = [(24 * 60 * 60, "days"), (60 * 60, "hours"), (60, "minutes")]
        .into_iter()
        .find(|(size, _)| seconds >= size * 2)
        .unwrap_or((1, "seconds"));
    format!("{} {unit}", (seconds + size / 2) / size)
}

/// One attachment's clock advisory. It holds no lock while it publishes, so a
/// consumer that keeps a `clock_health` borrow stalls nothing else.
pub(crate) struct ClockWorker {
    pub(crate) current: Arc<ArcSwap<Incarnation>>,
    pub(crate) generation: watch::Receiver<AccountGeneration>,
    pub(crate) delivery: Arc<crate::delivery::ChangeDelivery>,
    pub(crate) subscriber_notify: Arc<Notify>,
    pub(crate) shutdown: CancellationToken,
    pub(crate) health: watch::Sender<ClockHealth>,
    pub(crate) skew_warn: Duration,
}

impl ClockWorker {
    fn subscribe(&self) -> (AccountGeneration, Option<AccountStream<ServerClockReading>>) {
        let installed = self.current.load();
        (installed.generation(), installed.account().server_clocks())
    }

    pub(crate) async fn run(mut self) {
        let mut judge = Judge::new(self.skew_warn);
        let (mut serving, mut readings) = self.subscribe();
        let mut sweep = tokio::time::interval(SWEEP);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // Registered before the offer below, or a consumer arriving in
            // between would wait for the next sweep.
            let subscribed = Arc::clone(&self.subscriber_notify);
            let subscribed = subscribed.notified();
            tokio::pin!(subscribed);
            subscribed.as_mut().enable();

            // The generation watch trails the swap, so the installed account
            // itself says whether a reading or a warning still concerns it.
            // A swap after this check follows a decision that was right when
            // it was made.
            judge.expire(Now::sample());
            judge.announce(|warning| {
                self.current.load().generation() == serving
                    && self
                        .delivery
                        .offer_warning(crate::EventScope::Account, warning)
            });
            let health = judge.health();
            self.health.send_if_modified(|published| {
                let changed = *published != health;
                if changed {
                    *published = health;
                }
                changed
            });

            let reading = async {
                match &mut readings {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            };
            let reading = tokio::select! {
                () = self.shutdown.cancelled() => return,
                Ok(()) = self.generation.changed() => None,
                () = &mut subscribed => continue,
                _ = sweep.tick() => continue,
                reading = reading => {
                    if reading.is_none() {
                        readings = None;
                        continue;
                    }
                    reading
                }
            };
            if self.current.load().generation() != serving {
                (serving, readings) = self.subscribe();
                judge.reinstalled();
            } else if let Some(reading) = reading {
                judge.observe(reading, Now::sample());
            }
        }
    }
}

#[cfg(test)]
#[path = "clock_tests.rs"]
mod tests;
