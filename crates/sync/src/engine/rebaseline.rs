//! The rebaseline repair drive (rulings 3 to 7 and link 4c of the consumer
//! rebaseline design; contract in `reference/sync/rebaseline.md`, "Rebaseline sweeps").
//!
//! One worker per attachment. For each outstanding scope demand whose scope
//! has an installed continuation it runs attempts (ruling 13 of the design):
//! holding the scope's establishment owner, Begin to every live numbered
//! receiver (the attempt's cohort) in the cut that closes the scope's
//! observation gate, the provider's authoritative enumeration of the
//! installed cursor's domain on tagged pages to the cohort only, then, under
//! the scope's drive lease, the writer's splice: a complete End carrying the
//! provider's rebased cursor R, installed at the next chain position.
//! Anything less ends the attempt with a tokenless incomplete End and a
//! backoff; the demand stays.
//!
//! The lease is taken for the splice only. An Outlook user expects new mail to
//! arrive while the mailbox is verified, so polls and pushes keep publishing
//! during the walk. That needs no comparison of R with the live position: R
//! closes over the walk's own entries (`Account::rebaseline_stream`), the End
//! replaces the domain with exactly those, and the drives after it report
//! everything since R again, whatever was published in between.
//!
//! Every publication of an attempt is made in the registry cut that rechecks
//! the continuation key the attempt sampled (registry generation, scope
//! fence, incarnation, lane and chain) and its domain, so a cutover, reset,
//! reinstall or chain restart voids the attempt rather than letting it speak
//! for a view it did not walk. The planner samples the key - and with it the
//! fence - BEFORE loading the account handle and requires it unchanged after,
//! so a handle and a key of different incarnations are never paired: the
//! cutover swaps the handle and bumps the generation in one critical section.
//! The committed topology the planner reads is the registry under that
//! generation: a scope with an installed entry there is one the committed
//! incarnation serves.
//!
//! The worker also drives the account demand's re-evaluation: on every
//! certificate and every tick while one is outstanding it asks the writer
//! (`ReevaluateRebaseline`), which is level-triggered.

use super::*;

use bifrost_types::{Change, Rebaseline, RebaselineDomain};
use futures::{FutureExt, StreamExt};

use crate::cursor::continuation::ContinuationKey;
use crate::delivery::{EventScope, MultiplexerEvent, ReceiverSequence};
use crate::engine::writer::rebaseline::{DomainProbe, EndDelivery, EndRequest, end_event};

const FIRST_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// A provider that cannot classify the installed cursor will not learn to
/// before a replacement; retry rarely.
const UNSUPPORTED_BACKOFF: Duration = Duration::from_secs(1800);
/// The longest wait a costly failed walk earns (`Attempt::Incomplete`).
const MAX_COST_BACKOFF: Duration = Duration::from_secs(3600);
/// Attempts walking at once. Each holds a sync permit for its whole walk, so
/// an account with many folders to verify must not spend them all: the polls
/// that bring new mail need the rest.
const MAX_ATTEMPTS: usize = 2;

/// [`MAX_ATTEMPTS`], or fewer where the provider can walk fewer scopes at once
/// and still poll. An IMAP walk keeps a session for its length, and at the
/// default pool size a second one would leave no session for new mail.
fn walk_ceiling(account: &dyn Account) -> usize {
    account
        .establishment_concurrency()
        .map_or(MAX_ATTEMPTS, |walks| walks.get().min(MAX_ATTEMPTS))
}
/// The worker's level-triggered tick while any demand is outstanding.
const TICK: Duration = Duration::from_secs(30);

/// How one attempt ended.
enum Attempt {
    /// A complete End reached these cohort members; the demand settles when
    /// one acknowledges it.
    Delivered(Held),
    /// The attempt ended without a complete End. When the provider's walk is
    /// what failed, how long it ran: the next one waits at least as long, so
    /// a mailbox that can never be verified does not spend all its quota on
    /// trying. Zero for an interruption from this side.
    Incomplete(Duration),
    /// The provider cannot rebaseline this cursor.
    Unsupported,
    /// No installed continuation, or the view moved while planning.
    NotReady,
    /// No numbered receiver took the Begin.
    NoReceivers,
    /// Detach or shutdown.
    Stopped,
}

/// A delivered complete End that may still be acknowledged.
struct Held {
    demand: uuid::Uuid,
    key: ContinuationKey,
    domain: RebaselineDomain,
    domain_of: DomainProbe,
    cohort: Vec<ReceiverSequence>,
}

struct ReadinessRetry {
    demand: uuid::Uuid,
    continuation: Option<ContinuationKey>,
    delay: Duration,
    not_before: tokio::time::Instant,
}

#[derive(Default)]
struct ScopeState {
    not_before: Option<tokio::time::Instant>,
    backoff: Option<Duration>,
    /// The continuation the last attempt ran on. Its backoff says nothing
    /// about another one: a folder whose selection was replaced is repaired
    /// without waiting out what the old one cost.
    failed_on: Option<ContinuationKey>,
    readiness: Option<ReadinessRetry>,
    /// When this scope last took an attempt slot. The slots are few, so the
    /// scope that waited longest goes first; otherwise a few folders that keep
    /// failing would hold a healthy one off for good.
    attempted: Option<tokio::time::Instant>,
    /// The cohort of a delivered complete End for `demand`. While one of them
    /// is live, that End can still be acknowledged: no new attempt.
    held: Option<Held>,
    /// The demand an unsupported-provider warning was already published for.
    warned: Option<uuid::Uuid>,
}

impl ScopeState {
    fn waiting_for_readiness(
        &mut self,
        demand: uuid::Uuid,
        continuation: Option<ContinuationKey>,
        now: tokio::time::Instant,
    ) -> bool {
        self.readiness = self
            .readiness
            .take()
            .filter(|retry| retry.demand == demand && retry.continuation == continuation);
        self.readiness
            .as_ref()
            .is_some_and(|retry| retry.not_before > now)
    }

    fn defer_readiness(
        &mut self,
        demand: uuid::Uuid,
        continuation: Option<ContinuationKey>,
        now: tokio::time::Instant,
    ) {
        let delay = self
            .readiness
            .as_ref()
            .map_or(FIRST_BACKOFF, |retry| (retry.delay * 2).min(MAX_BACKOFF));
        self.readiness = Some(ReadinessRetry {
            demand,
            continuation,
            delay,
            not_before: now + delay,
        });
    }

    fn fail(&mut self, floor: Duration) {
        crate::telemetry::retry("rebaseline");
        let next = self
            .backoff
            .map_or(FIRST_BACKOFF, |delay| (delay * 2).min(MAX_BACKOFF))
            .max(floor);
        self.backoff = Some(next);
        self.not_before = Some(tokio::time::Instant::now() + next);
    }
}

pub(super) async fn run(slot: Arc<AccountSlot>) {
    drain_attempts(async |running| {
        tokio::select! {
            biased;
            () = slot.shutdown.cancelled() => {}
            () = drive(&slot, running) => {}
        }
    })
    .await;
}

async fn drain_attempts<T: Send + 'static>(drive: impl AsyncFnOnce(&mut tokio::task::JoinSet<T>)) {
    let mut running = tokio::task::JoinSet::new();
    let result = std::panic::AssertUnwindSafe(async { drive(&mut running).await })
        .catch_unwind()
        .await;
    // Closing an enterprise account must release its active repair streams,
    // drive leases and establishment owners before closing the provider.
    // Dropping the JoinSet only requests cancellation. Joining witnesses it.
    running.shutdown().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// The walks running now. An attempt gives its slot back when its walk ends:
/// it may then wait for a live drive to finish, however long that takes, and
/// other folders must not wait with it.
#[derive(Default)]
struct Walks {
    running: std::sync::atomic::AtomicUsize,
    ended: tokio::sync::Notify,
}

impl Walks {
    fn count(&self) -> usize {
        self.running.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn start(self: &Arc<Self>) -> WalkSlot {
        self.running
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        WalkSlot(Arc::clone(self))
    }
}

struct WalkSlot(Arc<Walks>);

impl Drop for WalkSlot {
    fn drop(&mut self) {
        self.0
            .running
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.0.ended.notify_one();
    }
}

/// Order scopes by their last attempt, the ones never attempted first.
fn longest_wait_first<D>(
    demands: &mut [(&CursorScope, D)],
    scopes: &HashMap<CursorScope, ScopeState>,
) {
    demands.sort_by_key(|(scope, _)| scopes.get(*scope).and_then(|state| state.attempted));
}

/// The scope, the demand, the continuation the attempt ran on, how it ended.
type AttemptResult = (CursorScope, uuid::Uuid, Option<ContinuationKey>, Attempt);

async fn drive(slot: &Arc<AccountSlot>, running: &mut tokio::task::JoinSet<AttemptResult>) {
    let writer = slot.writer();
    let mut scopes: HashMap<CursorScope, ScopeState> = HashMap::new();
    let mut in_flight: HashMap<tokio::task::Id, CursorScope> = HashMap::new();
    let walks = Arc::new(Walks::default());
    loop {
        let certified = slot.cursors.continuation_notified();
        let subscribed = slot.subscriber_notify.notified();
        let gapped = slot.coverage.delivery_gap_raised();
        tokio::pin!(certified, subscribed, gapped);
        certified.as_mut().enable();
        subscribed.as_mut().enable();
        gapped.as_mut().enable();
        // A live delivery gap is work even with no durable demand yet: the
        // writer turns it into one (`reevaluate_rebaseline` records gaps
        // first). Read after the wake is armed, so a gap raised in between
        // still wakes the loop.
        let gaps = slot.coverage.has_delivery_gaps();
        // Recheck gaps and cursor continuity before reading the durable
        // demands so a newly owed folder repair can start this pass.
        if (gaps || slot.cursors.has_lost_continuity())
            && matches!(
                writer.reevaluate_rebaseline().await,
                Err(Error::ShuttingDown)
            )
        {
            return;
        }
        let ledger = match writer.get_ledger().await {
            Ok(ledger) => ledger,
            Err(Error::ShuttingDown) => return,
            Err(_) => {
                tokio::time::sleep(FIRST_BACKOFF).await;
                continue;
            }
        };
        let owed: Vec<_> = ledger
            .rebaseline_demands()
            .iter()
            .filter_map(|demand| match &demand.target {
                crate::RebaselineTarget::Scope(scope) => Some((scope, demand)),
                _ => None,
            })
            .collect();
        // Kept for a staged demand too: if its reattach aborts, the demand it
        // replaced comes back, with an End that may still be acknowledged.
        scopes.retain(|scope, _| owed.iter().any(|(owed, _)| *owed == scope));
        let mut demands: Vec<_> = owed
            .into_iter()
            // A reattach's staged demand waits for its cutover: the writer
            // refuses its End before it, so do not spend an enumeration.
            .filter(|(_, demand)| slot.coverage.staged_demand_sweepable(&ledger, demand.id))
            .collect();
        let parent = ledger
            .rebaseline_demands()
            .iter()
            .any(|demand| demand.target == crate::RebaselineTarget::Account);
        // Level-triggered: also retries an End accepted while its position
        // was not yet durable whose settlement a store failure interrupted.
        if (parent || !demands.is_empty())
            && matches!(
                writer.reevaluate_rebaseline().await,
                Err(Error::ShuttingDown)
            )
        {
            return;
        }
        longest_wait_first(&mut demands, &scopes);
        let now = tokio::time::Instant::now();
        let receivers = slot.delivery.has_numbered_subscriber();
        let ceiling = walk_ceiling(slot.current.load_full().as_ref().as_ref());
        for (scope, owed) in demands {
            let demand = owed.id;
            if walks.count() >= ceiling || !receivers {
                break;
            }
            if in_flight.values().any(|running| running == scope) {
                continue;
            }
            // A sweep refuses the backfill's pages for as long as it runs, so
            // an unfinished backfill that is getting further goes first,
            // whatever the sweep is owed for. If it stalls, the user still
            // gets the repair.
            if slot.coverage.backfill_holds_turn(scope) {
                continue;
            }
            let state = scopes.entry(scope.clone()).or_default();
            let continuation = slot
                .cursors
                .continuation_key(scope, &slot.coverage)
                .map(|(key, _)| key);
            // A missing or moving view should cost progressively less work.
            // An Outlook user expects a restored folder to catch up as soon
            // as the engine sees its new cursor or a new repair demand.
            if continuation.is_some()
                && state.failed_on.is_some_and(|key| Some(key) != continuation)
            {
                state.failed_on = None;
                state.not_before = None;
                state.backoff = None;
            }
            if state.waiting_for_readiness(demand, continuation, now)
                || state.not_before.is_some_and(|at| at > now)
            {
                continue;
            }
            state.not_before = None;
            if let Some(held) = &state.held {
                // Still settleable only while its continuation and domain are
                // the ones it was issued on (the writer's own test): a
                // cutover, reset or reclassification makes it stale, and the
                // scope is swept again even with the cohort still live.
                let current = slot
                    .cursors
                    .continuation_key(scope, &slot.coverage)
                    .is_some_and(|(current, entry)| {
                        current == held.key
                            && (held.domain_of)(&entry.cursor).as_ref() == Some(&held.domain)
                    });
                if held.demand == demand && current && slot.delivery.any_live(&held.cohort) {
                    continue;
                }
                state.held = None;
            }
            state.attempted = Some(now);
            let warn = state.warned != Some(demand);
            let attempt_slot = Arc::clone(slot);
            let task_scope = scope.clone();
            let walk = walks.start();
            let handle = running.spawn(async move {
                // A reattach may land before the attempt starts. What it then
                // costs is the continuation's it ran on.
                let mut ran_on = continuation;
                let outcome =
                    attempt(&attempt_slot, &task_scope, demand, warn, walk, &mut ran_on).await;
                (task_scope, demand, ran_on, outcome)
            });
            in_flight.insert(handle.id(), scope.clone());
        }
        let wake = scopes
            .values()
            .flat_map(|state| {
                [
                    state.not_before,
                    state.readiness.as_ref().map(|retry| retry.not_before),
                ]
                .into_iter()
                .flatten()
            })
            .filter(|at| *at > now)
            .min()
            .map_or(now + TICK, |at| at.min(now + TICK));
        tokio::select! {
            () = &mut certified => {}
            () = &mut gapped => {}
            () = walks.ended.notified() => {}
            () = &mut subscribed, if !receivers => {}
            () = tokio::time::sleep_until(wake) => {}
            Some(joined) = running.join_next_with_id(), if !running.is_empty() => {
                let (scope, demand, continuation, outcome) = match joined {
                    Ok((id, result)) => {
                        in_flight.remove(&id);
                        result
                    }
                    // A panicked attempt frees its scope and backs off. Its
                    // `AttemptGuard` already sent the cohort the incomplete
                    // End while unwinding.
                    Err(error) => {
                        if let Some(scope) = in_flight.remove(&error.id()) {
                            scopes.entry(scope).or_default().fail(Duration::ZERO);
                        }
                        continue;
                    }
                };
                let state = scopes.entry(scope.clone()).or_default();
                if !matches!(outcome, Attempt::NotReady) {
                    state.readiness = None;
                }
                match outcome {
                    Attempt::Delivered(mut held) => {
                        state.backoff = None;
                        state.not_before = None;
                        held.demand = demand;
                        state.held = Some(held);
                    }
                    Attempt::Incomplete(cost) => {
                        state.failed_on = continuation;
                        state.fail(cost.min(MAX_COST_BACKOFF));
                        slot.coverage.yield_to_backfill(&scope);
                    }
                    Attempt::Unsupported => {
                        // The notice went out with this refusal (or an
                        // earlier one for the same demand).
                        state.warned = Some(demand);
                        state.failed_on = continuation;
                        state.fail(UNSUPPORTED_BACKOFF);
                    }
                    Attempt::NotReady => state.defer_readiness(
                        demand, continuation, tokio::time::Instant::now(),
                    ),
                    Attempt::NoReceivers => {
                        state.not_before = Some(tokio::time::Instant::now() + FIRST_BACKOFF);
                    }
                    Attempt::Stopped => return,
                }
            }
        }
    }
}

fn begin_event(
    scope: &CursorScope,
    demand: uuid::Uuid,
    attempt: uuid::Uuid,
    domain: RebaselineDomain,
) -> MultiplexerEvent {
    MultiplexerEvent::unacked(
        EventScope::Cursor(scope.clone()),
        Arc::new(SyncEvent::Batch(bifrost_types::Batch {
            items: vec![Change::Rebaseline(Rebaseline::Begin {
                demand: *demand.as_bytes(),
                attempt: *attempt.as_bytes(),
                domain,
            })],
            page_boundary: bifrost_types::PageBoundary::Page,
            server_latency: Duration::ZERO,
            bytes_in: 0,
            checkpoint: None,
        })),
    )
}

/// Ends an attempt however it ends: an explicit incomplete exit, a panic
/// unwinding through the attempt (a provider stream, the enumeration, the
/// writer call), or the task's cancellation during the worker's child drain.
/// Armed before the Begin cut.
///
/// On drop, in this order: the tokenless incomplete End to the cohort
/// members still live, so a consumer drops the attempt's stage; the release
/// of the attempt's terminal and observation gate; then the activity guard,
/// so a pause or `checkpoint_now` never reports quiescence before the End is
/// decided. Who sends the End is decided under the delivery and coverage
/// locks (`PendingCoverage::with_rebaseline_unit`), not by this guard: the
/// incomplete End is refused once the writer's complete End reached a
/// receiver, and the writer's is refused once this one went out, so a lost
/// reply or a cancellation racing the splice cannot send both. While the
/// complete End is completing, the release is refused too and the writer
/// reopens the gate after installing the rebased cursor.
///
/// A detach closes delivery before it stops the workers, so an attempt
/// cancelled by a detach sends nothing: the end of the stream discards the
/// stage (`reference/sync/rebaseline.md`, consumer contract).
struct AttemptGuard {
    delivery: Arc<crate::delivery::ChangeDelivery>,
    coverage: Arc<crate::cursor::PendingCoverage>,
    scope: CursorScope,
    demand: uuid::Uuid,
    attempt: uuid::Uuid,
    /// The receivers that took the Begin; empty until the Begin answers.
    cohort: Vec<ReceiverSequence>,
    activity: Option<crate::control::SyncActivityGuard>,
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        // Unfenced: it authorizes nothing, and a reset racing it must not
        // leave the consumer's attempt open. Refused (nothing sent) when no
        // Begin went out or the End was already decided.
        let _ = self.delivery.send_rebaseline_unit(
            || {
                Some(end_event(
                    &self.scope,
                    self.demand,
                    self.attempt,
                    false,
                    None,
                    None,
                ))
            },
            Some(&self.cohort),
            true,
            &self.coverage,
            &self.scope,
            None,
            crate::cursor::coverage::RebaselineUnit::End {
                attempt: *self.attempt.as_bytes(),
                complete: false,
            },
        );
        // Observations made while the attempt held the gate are refused even
        // after it reopens: the epoch moves again.
        let _ = self.delivery.release_rebaseline_attempt(
            &self.coverage,
            &self.scope,
            *self.attempt.as_bytes(),
        );
        drop(self.activity.take());
    }
}

/// Answers once the drive boundary asks for anything but `Run`: a pause, a
/// stop or a `checkpoint_now` must never wait out an attempt that holds the
/// account's activity.
async fn boundary_requested(boundary: &mut crate::cancel::BoundaryView) {
    loop {
        if boundary.peek() != crate::cancel::BoundaryRequest::Run {
            return;
        }
        if boundary.changed().await.is_none() {
            return;
        }
    }
}

/// The registry cut: the scope's continuation is still `key` and its domain
/// still `domain`.
fn view_is(
    keyed: Option<(ContinuationKey, &crate::cursor::RegisteredCursor)>,
    key: ContinuationKey,
    domain: &RebaselineDomain,
    domain_of: &DomainProbe,
) -> bool {
    keyed.is_some_and(|(current, entry)| {
        current == key && domain_of(&entry.cursor).as_ref() == Some(domain)
    })
}

async fn attempt(
    slot: &AccountSlot,
    scope: &CursorScope,
    demand: uuid::Uuid,
    warn: bool,
    walk_slot: WalkSlot,
    ran_on: &mut Option<ContinuationKey>,
) -> Attempt {
    let coverage = &slot.coverage;
    let cursors = &slot.cursors;
    // Polling gave this scope up; a walk could not be spliced at its end.
    if cursors.scope_is_parked(scope) {
        return Attempt::NotReady;
    }
    // Key (and with it the fence) first, handle second, key again.
    let Some((key, entry)) = cursors.continuation_key(scope, coverage) else {
        return Attempt::NotReady;
    };
    let incarnation = slot.current.load_full();
    if cursors
        .continuation_key(scope, coverage)
        .map(|(key, _)| key)
        != Some(key)
    {
        return Attempt::NotReady;
    }
    *ran_on = Some(key);
    let account: &dyn Account = incarnation.as_ref().as_ref();
    // The slot was granted by the ceiling of the account installed then.
    if walk_slot.0.count() > walk_ceiling(account) {
        return Attempt::NotReady;
    }
    let domain = match account.rebaseline_domain(&entry.cursor) {
        Ok(domain) => domain,
        Err(error) if !warn => {
            tracing::debug!(target: "bifrost.sync.changes", scope = ?scope, error = %error,
                "rebaseline still unsupported for this scope");
            return Attempt::Unsupported;
        }
        Err(error) => {
            slot.delivery.publish_warning(
                EventScope::Cursor(scope.clone()),
                bifrost_types::Warning::user_safe(
                    bifrost_types::WarningKind::Engine(
                        bifrost_types::EngineNotice::RebaselineUnsupported,
                    ),
                    "this folder cannot be re-verified against the server yet; \
                     its rebaseline stays owed",
                )
                .with_error(error),
            );
            return Attempt::Unsupported;
        }
    };
    let probe_account = Arc::clone(&incarnation);
    let domain_of: DomainProbe = Arc::new(move |cursor| {
        probe_account
            .as_ref()
            .as_ref()
            .rebaseline_domain(cursor)
            .ok()
    });
    let expected_identity = account.cursor_identity(&entry.cursor);
    // Exclusion (ruling 13), in the order every holder takes them: the
    // establishment owner (no fusion or establishment walk of the scope runs
    // during the attempt; a preempting reset cancels it), then scheduler
    // admission for the walk. The drive lease waits for the splice.
    let owner = coverage.establishment_owner(scope);
    let (_owned, preempted) = tokio::select! {
        () = slot.shutdown.cancelled() => return Attempt::Stopped,
        owned = owner.acquire_preemptible(&slot.shutdown) => owned,
    };
    let account_id = slot.account_id.clone();
    let drive_start = slot.drive_start(&account_id);
    let admission = drive_start.admit_drive(
        bifrost_types::ThrottleWork::Scope(scope),
        crate::scheduler::WorkKind::Backfill,
    );
    // A reset preempting the establishment owner must not wait out a
    // throttled admission.
    let admitted = match tokio::select! {
        () = preempted.cancelled() => return Attempt::NotReady,
        admitted = admission => admitted,
    } {
        Ok(admitted) => admitted,
        Err(crate::engine::drive_start::StartRefused::ShuttingDown) => return Attempt::Stopped,
        Err(_) => return Attempt::NotReady,
    };
    if !Arc::ptr_eq(&admitted.incarnation, &incarnation) || cursors.scope_is_parked(scope) {
        return Attempt::NotReady;
    }
    let attempt = uuid::Uuid::new_v4();
    let crate::engine::drive_start::Admitted {
        activity, permit, ..
    } = admitted;
    // Every exit from here, a panic or a cancellation included, ends the
    // attempt through this guard: the End owed for a Begin that went out,
    // the gate, then the activity.
    let mut ending = AttemptGuard {
        delivery: Arc::clone(&slot.delivery),
        coverage: Arc::clone(coverage),
        scope: scope.clone(),
        demand,
        attempt,
        cohort: Vec::new(),
        activity: Some(activity),
    };
    // Begin closes the scope's observation gate in its own cut: from here no
    // backfill page or repair hint observed before the splice is applied.
    // The cursor walked is the one installed at this cut.
    let Some((cohort, installed)) = cursors.with_continuation(scope, coverage, |keyed| {
        let installed = keyed.map(|(_, entry)| entry.cursor.clone())?;
        if !view_is(keyed, key, &domain, &domain_of)
            || !coverage.close_observation_in_turn(scope, *attempt.as_bytes())
        {
            return None;
        }
        let (_, cohort) = slot.delivery.send_rebaseline_unit(
            || Some(begin_event(scope, demand, attempt, domain.clone())),
            None,
            true,
            coverage,
            scope,
            Some(key.fence),
            crate::cursor::coverage::RebaselineUnit::Begin(*attempt.as_bytes()),
        )?;
        Some((cohort, installed))
    }) else {
        return Attempt::NotReady;
    };
    ending.cohort.clone_from(&cohort);
    if cohort.is_empty() {
        return Attempt::NoReceivers;
    }
    let mut admission = crate::engine::drive_start::StreamAdmission {
        scheduler: &slot.scheduler,
        account_id: &account_id,
        control: &slot.control,
        permit: Some(permit),
        kind: crate::scheduler::WorkKind::Backfill,
    };
    // No End of this attempt can go out once nobody is left who took the
    // Begin, or a topology cut had its stage discarded.
    let took_begin = cohort.clone();
    let over = || {
        !slot.delivery.any_live(&took_begin)
            || !coverage.rebaseline_attempt_open(scope, *attempt.as_bytes())
    };
    let mut boundary = slot.control.drive_boundary();
    let started = tokio::time::Instant::now();
    // The provider calls run in the backfill class, behind anything a user
    // opens meanwhile.
    let walk = crate::scheduler::WorkKind::Backfill
        .class()
        .scope(enumerate(
            slot,
            &mut admission,
            account,
            scope,
            demand,
            attempt,
            key,
            &domain,
            &domain_of,
            &installed,
            expected_identity.as_ref(),
            &cohort,
        ));
    let walked = tokio::select! {
        () = preempted.cancelled() => Err(WalkEnd::Interrupted),
        () = boundary_requested(&mut boundary) => Err(WalkEnd::Interrupted),
        () = coverage.once_over(over) => Err(WalkEnd::Interrupted),
        walked = walk => walked,
    };
    // The permit goes before the lease wait: a poll holding the lease may be
    // queued for one. The activity guard stays held through the writer's
    // decision, so a pause or a `checkpoint_now` never reports quiescence
    // with a splice still queued.
    drop(admission);
    drop(walk_slot);
    // Each incomplete exit below ends the attempt through `ending`.
    let rebased = match walked {
        Ok(rebased) => rebased,
        Err(WalkEnd::Interrupted) => return Attempt::Incomplete(Duration::ZERO),
        Err(WalkEnd::Unproven) => return Attempt::Incomplete(started.elapsed()),
    };
    // Only the WAIT for the lease gives way to a reset, a pause or a detach.
    // Once it is held the writer's answer is awaited, or a delivered End
    // would be forgotten and the scope swept again.
    let held = tokio_util::sync::CancellationToken::new();
    let interrupted = async {
        tokio::select! {
            biased;
            () = held.cancelled() => std::future::pending().await,
            () = preempted.cancelled() => {}
            () = slot.shutdown.cancelled() => {}
            () = coverage.fence_moved(scope, key.fence) => {}
            () = boundary_requested(&mut boundary) => {}
            () = coverage.once_over(over) => {}
        }
    };
    let leased = cursors.with_drive_entry(scope, |leased, _generation| {
        held.cancel();
        let stop = preempted.is_cancelled()
            || slot.control.drive_boundary().peek() != crate::cancel::BoundaryRequest::Run;
        let (domain, domain_of) = (domain.clone(), Arc::clone(&domain_of));
        async move {
            // Dropped before the lease goes, however this ends: a drive that
            // starts from the old entry next must not be overtaken by a
            // splice still queued at the writer. `ending`'s incomplete End is
            // refused once the complete End reached a receiver (the writer
            // reopened the gate when it installed R), and sent otherwise - a
            // stale splice, a writer error, or a writer that stood down
            // before serving the request.
            let _ending = ending;
            if stop {
                return Attempt::Incomplete(Duration::ZERO);
            }
            let delivered = slot
                .writer()
                .deliver_rebaseline_end(EndRequest {
                    scope: scope.clone(),
                    demand,
                    attempt,
                    key,
                    domain: domain.clone(),
                    domain_of: Arc::clone(&domain_of),
                    leased,
                    rebased,
                    cohort,
                })
                .await;
            match delivered {
                Ok(EndDelivery::Delivered(reached)) => Attempt::Delivered(Held {
                    demand,
                    key,
                    domain,
                    domain_of,
                    cohort: reached,
                }),
                Err(Error::ShuttingDown) => Attempt::Stopped,
                Ok(EndDelivery::Stale) | Err(_) => Attempt::Incomplete(Duration::ZERO),
            }
        }
    });
    let outcome = tokio::select! {
        biased;
        () = interrupted => return Attempt::Incomplete(Duration::ZERO),
        leased = leased => match leased {
            crate::cursor::DriveOutcome::Completed(outcome) => outcome,
            crate::cursor::DriveOutcome::Retired | crate::cursor::DriveOutcome::Superseded => {
                return Attempt::Incomplete(Duration::ZERO);
            }
        },
    };
    if matches!(outcome, Attempt::Delivered(_)) {
        // The End took back mail that arrived since R, and the next drive
        // brings it again. Ask for that drive now. Only a hint: the cadence
        // gets there without it.
        crate::multiplexer::ScopeWake::capture(cursors, scope, incarnation.generation())
            .enqueue(&slot.scope_tokens, scope);
    }
    outcome
}

/// Why a walk gave no rebased cursor.
enum WalkEnd {
    /// This side stopped it: a pause, a reset, a cutover, no reader left.
    Interrupted,
    /// The provider's walk failed or proved too little.
    Unproven,
}

/// Publish the provider's enumeration on tagged pages, to the cohort. Answers
/// the provider's rebased cursor when every page and the completion were
/// complete over the installed selection. The first page that is not ends the
/// walk: nothing after it could make the sweep whole.
#[allow(clippy::too_many_arguments)]
async fn enumerate(
    slot: &AccountSlot,
    admission: &mut crate::engine::drive_start::StreamAdmission<'_>,
    account: &dyn Account,
    scope: &CursorScope,
    demand: uuid::Uuid,
    attempt: uuid::Uuid,
    key: ContinuationKey,
    domain: &RebaselineDomain,
    domain_of: &DomainProbe,
    cursor: &bifrost_types::ChangeCursor,
    identity: Option<&bifrost_types::IdentityGeneration>,
    cohort: &[ReceiverSequence],
) -> Result<bifrost_types::ChangeCursor, WalkEnd> {
    let coverage = &slot.coverage;
    let mut boundary = slot.control.drive_boundary();
    let mut stream = account.rebaseline_stream(cursor);
    let mut generation = slot.account_generation_tx.subscribe();
    loop {
        // A page reservation may have released the permit; take it again
        // before asking the provider for more.
        if admission.resume().await.is_err() {
            return Err(WalkEnd::Interrupted);
        }
        // A pending provider poll must not outlive a pause, a reset of the
        // scope or a cutover: each ends the attempt.
        let event = tokio::select! {
            () = slot.shutdown.cancelled() => return Err(WalkEnd::Interrupted),
            _ = boundary.publication_interrupted() => return Err(WalkEnd::Interrupted),
            () = coverage.fence_moved(scope, key.fence) => return Err(WalkEnd::Interrupted),
            _ = generation.changed() => return Err(WalkEnd::Interrupted),
            event = stream.next() => event.ok_or(WalkEnd::Unproven)?,
        };
        let (listed, server_latency, bytes_in) = match event {
            bifrost_types::InventoryEvent::Batch(page) => {
                if !page.coverage.is_complete() || page.identity.as_ref() != identity {
                    return Err(WalkEnd::Unproven);
                }
                let removals = crate::inventory_walk::removals(scope, &page.removed)
                    .map_err(|_| WalkEnd::Unproven)?;
                let items: Vec<Change> = crate::inventory_walk::listed(&page.items)
                    .chain(removals)
                    .collect();
                (items, page.server_latency, page.bytes_in)
            }
            bifrost_types::InventoryEvent::Listed(page) => {
                let items = page
                    .items
                    .into_iter()
                    .map(|object| Change::Rebaseline(Rebaseline::Listed(object)))
                    .collect();
                (items, page.server_latency, page.bytes_in)
            }
            // A sweep is one piece: a position in it is of no use.
            bifrost_types::InventoryEvent::Progress(_)
            | bifrost_types::InventoryEvent::Position(_) => continue,
            bifrost_types::InventoryEvent::Warning(warning) => {
                // An item the walk could not represent: the enumeration is
                // not authoritative for it.
                slot.delivery
                    .publish_warning(EventScope::Cursor(scope.clone()), warning);
                return Err(WalkEnd::Unproven);
            }
            bifrost_types::InventoryEvent::Terminated(error) => {
                // Keep the classified cause visible; the demand stays owed
                // and the attempt retries with backoff.
                slot.delivery.publish_warning(
                    EventScope::Cursor(scope.clone()),
                    bifrost_types::Warning::skipped(
                        Some(bifrost_types::ErrorScope::Cursor(scope.clone())),
                        error,
                    ),
                );
                return Err(WalkEnd::Unproven);
            }
            bifrost_types::InventoryEvent::Done(done) => {
                let complete = done.coverage.is_complete()
                    && done.coverage.domain == bifrost_types::CoverageDomain::full(scope.clone())
                    && done.end == bifrost_types::PartitionEnd::Exhausted
                    && done.identity.as_ref() == identity;
                // The rebased cursor R: the baseline the sweep's projection
                // equals. A complete attempt without one cannot splice.
                // Never across a barrier, waived or not (ruling 6).
                let rebased = match done.checkpoint.accepted(false) {
                    Some(bifrost_types::Checkpoint::Change(rebased)) => rebased.clone(),
                    _ => return Err(WalkEnd::Unproven),
                };
                // A rebased cursor that already cannot carry a continuation
                // proof would install a repaired child no certificate can
                // ever validate: the sweep is not a repair, and its stage
                // must be discarded rather than applied.
                return (complete && !account.cursor_continuity_lost(&rebased))
                    .then_some(rebased)
                    .ok_or(WalkEnd::Unproven);
            }
            _ => return Err(WalkEnd::Unproven),
        };
        #[cfg(feature = "metrics")]
        let count = listed.len();
        let items = std::iter::once(Change::Rebaseline(Rebaseline::Entries {
            demand: *demand.as_bytes(),
            attempt: *attempt.as_bytes(),
        }))
        .chain(listed)
        .collect();
        let event = MultiplexerEvent::unacked(
            EventScope::Cursor(scope.clone()),
            Arc::new(SyncEvent::Batch(bifrost_types::Batch {
                items,
                page_boundary: bifrost_types::PageBoundary::Page,
                server_latency,
                bytes_in,
                checkpoint: None,
            })),
        );
        let reservation = slot
            .delivery
            .reserve_until(
                &mut boundary,
                Some((coverage.as_ref(), scope, key.fence)),
                Some(&slot.shutdown),
                || drop(admission.permit.take()),
            )
            .await
            .map_err(|_| WalkEnd::Interrupted)?;
        let sent = slot.cursors.with_continuation(scope, coverage, |keyed| {
            view_is(keyed, key, domain, domain_of).then(|| {
                slot.delivery.admit_rebaseline_page(
                    reservation,
                    event,
                    coverage,
                    scope,
                    key.fence,
                    *attempt.as_bytes(),
                    cohort,
                )
            })
        });
        if !matches!(sent, Some(crate::delivery::FencedSend::Sent(_))) {
            return Err(WalkEnd::Interrupted);
        }
        // Cohort pages bypass ordinary fan-out. Exclude the
        // synthetic Entries tag from the delivered item count.
        #[cfg(feature = "metrics")]
        if matches!(sent, Some(crate::delivery::FencedSend::Sent(true))) {
            crate::telemetry::data_page(count, bytes_in, server_latency);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_retry_backs_off_until_the_demand_changes() {
        let now = tokio::time::Instant::now();
        let demand = uuid::Uuid::new_v4();
        let mut state = ScopeState::default();

        state.defer_readiness(demand, None, now);
        let next = now + FIRST_BACKOFF;
        assert!(!state.waiting_for_readiness(demand, None, next));
        state.defer_readiness(demand, None, next);
        assert!(state.waiting_for_readiness(demand, None, next + FIRST_BACKOFF));

        let replacement = uuid::Uuid::new_v4();
        assert!(!state.waiting_for_readiness(replacement, None, next));
        state.defer_readiness(replacement, None, next);
        assert!(!state.waiting_for_readiness(replacement, None, next + FIRST_BACKOFF));
    }

    #[tokio::test]
    async fn syncdrain_repair_exit_witnesses_attempt_destructors() {
        let (started, entered) = tokio::sync::oneshot::channel();
        let (stream_owner, mut released) = tokio::sync::oneshot::channel::<()>();
        drain_attempts(async |running| {
            running.spawn(async move {
                started.send(()).unwrap();
                std::future::pending::<()>().await;
                drop(stream_owner);
            });
            entered.await.unwrap();
        })
        .await;
        assert!(
            matches!(
                released.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            ),
            "repair worker exited before its attempt released the stream owner"
        );
    }
}
