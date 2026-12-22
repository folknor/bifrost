//! Backfill partition runner.
//!
//! Walks `inventory_partition_stream(scope)` and forwards each `Batch`
//! as a `MultiplexerEvent` carrying inventory entries and removals plus
//! a `BackfillCheckpoint` checkpoint. The runner filters
//! each page through `LiveSupersedes`, which is intentionally never
//! populated - see that type's docs for why "we broadcast it" is not
//! evidence the consumer received it, and what a sound producer would
//! have to prove first.
//!
//! ## Checkpoint-durability contract
//!
//! Durable persistence is consumer-ack-deferred, mirroring
//! `drive_changes_stream`. The runner broadcasts each page and its
//! `BackfillCheckpoint` but does NOT write to `CheckpointStore`. The
//! consumer atomically persists the page items in their own store, then
//! calls `SyncEngine::ack` with the page's acknowledgement token;
//! the per-account ack writer, for an acknowledgement that advances the
//! durable checkpoint, writes it through `CheckpointStore::apply_transition`
//! and wakes pause / checkpoint waiters after publishing the durable boundary
//! and releasing the acknowledgement by publication identity.
//!
//! This closes the at-least-once gap an eager engine-side write would
//! open: a crash between broadcast and the consumer's write re-walks the
//! partition on restart, so no inventory page is lost. A plan of one
//! partition continues at the position the provider reported by the furthest
//! acknowledged page, if it reported one (`WalkProgress`); any other fixed plan
//! restarts from its first partition; an open-ended page walk resumes from
//! the furthest acknowledged row, past its window only when that row's batch
//! closed the window (`partitioner::WindowMark`). An eager write
//! would let the store record progress the consumer never durably
//! persisted, permanently losing that page's objects on cold start.
//!
//! ## Flow control
//!
//! The same acknowledgement is also what frees the backfill bound. The
//! runner waits, before registering a page, until the account has fewer than
//! `BackfillConfig::lane_capacity` published-but-unanswered backfill batches, so
//! it is not asked for the next page while the bound is full. That capacity is
//! not a separate ledger: it is the publication's own boundary registration in
//! `PendingCoverage` (see `crate::engine::backfill_bound`), which is why nothing here has
//! to remember to release anything.
//!
//! The page is then broadcast through `ChangeDelivery::publish_backfill`, which
//! sends it and stamps its publication with the receiver numbering as ONE step
//! under the delivery lock - that stamp is what later tells a page whose readers
//! have all gone from one a newly-arrived reader is about to acknowledge. Live
//! changes take no capacity, are never stamped, and are never delayed by a
//! parked backfill.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

use bifrost_types::{
    Account, BackfillCheckpoint, BackfillProgress, Checkpoint, CursorScope, InventoryEntry,
    InventoryPartition, ObjectId,
};
use futures::stream::StreamExt;

use crate::delivery::{EventScope, InventoryPublication, PageClaim};
use crate::error::Error;
use crate::inventory_walk::{InventoryPage, InventoryValidator, InventoryWalk, PageVerdict};

use super::partitioner::partition_key;

/// Default cap on `LiveSupersedes`. Beyond this many entries, the
/// oldest insertions are evicted via a FIFO ring so the set does not
/// grow unboundedly in long-running sessions.
pub const LIVE_SUPERSEDES_DEFAULT_CAP: usize = 100_000;

/// Side channel intended to let live `Created` changes pre-empt stale
/// inventory observations, so cold-start inventory does not emit an old
/// entry or removal after the live stream has already shown the object's
/// newer state.
///
/// The set is capped (default `LIVE_SUPERSEDES_DEFAULT_CAP`); on
/// overflow the oldest insertion is dropped.
///
/// # Nothing populates this set, deliberately
///
/// `BackfillRunner::run_partition` filters against it, but no producer
/// calls `add`, so it filters nothing. That is a considered decision,
/// not an oversight, and wiring the multiplexer or push reconciler into
/// it re-introduces silent data loss. Two independent reasons:
///
/// 1. **Broadcasting is not receiving.** The per-account channel is a
///    `tokio::broadcast`. The slot holds a sentinel receiver, so `send`
///    reports success even when no consumer is attached; a subscriber
///    that arrives later starts at the ring's tail and never sees
///    earlier values; and a subscriber that lags has values overwritten
///    out from under it, which this crate does not detect or replay.
///    Recording an id on `send` therefore records ids the consumer will
///    never receive - and suppressing the inventory copy of one of
///    those is permanent loss of that object for the session, because
///    the in-memory cursor has already advanced past it.
///
/// 2. **Selection and publication are separate operations.** Even with
///    a correct record trigger, backfill decides to keep an entry and
///    broadcasts it much later. A live change landing in that gap is
///    recorded too late to suppress anything, so the runner still
///    emits an entry for an object the live stream just destroyed.
///    Any working design has to make "decide + publish" indivisible for
///    a given id on both sides.
///
/// The only sound record trigger this engine has is the consumer ack:
/// `SyncEngine::ack` is what the crate already treats as
/// proof of receipt, precisely because broadcast delivery is not. A
/// correct implementation buffers ids as pending, keyed by the
/// checkpoint of the batch carrying them, and promotes them to
/// suppressing only once that checkpoint is acked - with a policy for
/// batches whose `checkpoint` is `None`, since those can never be
/// promoted, and a bound on the pending buffer.
///
/// That is worth building only if the duplicate is expensive, and it is
/// not: consumers must already tolerate a repeated entry, because a
/// crash mid-plan re-walks every partition and re-emits acked pages
/// (see the module docs), and an entry is an observation with no
/// freshness claim, which a consumer already reconciles against what it
/// holds (see `Change::Inventory`). An unpopulated set costs duplicates
/// the consumer already absorbs. A wrongly populated one drops mail.
#[derive(Debug)]
pub struct LiveSupersedes {
    inner: Mutex<LiveSupersedesInner>,
    cap: usize,
}

#[derive(Debug, Default)]
struct LiveSupersedesInner {
    /// Insertion order for ring eviction. One slot per `add` that did
    /// not collide; on overflow the front slot is popped and its id
    /// removed from `present`.
    ///
    /// `order` is a superset of `present`: `take` removes from
    /// `present` only and leaves a tombstone slot here, so the ring can
    /// hold ids the set no longer suppresses. Eviction reclaims those
    /// slots for free as they reach the front - popping a tombstone
    /// removes nothing from `present`, which lets `present` grow back
    /// toward `cap`. The two therefore reconverge without any scan.
    order: VecDeque<ObjectId>,
    /// The authoritative membership. `take` and `add` both decide
    /// purely from this; `order` only decides eviction ORDER, never
    /// whether an id is suppressed.
    present: std::collections::HashSet<ObjectId>,
}

impl Default for LiveSupersedes {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveSupersedes {
    /// Construct with the default cap.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(LIVE_SUPERSEDES_DEFAULT_CAP)
    }

    /// Construct with a specific cap. Useful for tests that want to
    /// observe ring-eviction behavior cheaply.
    #[must_use]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            inner: Mutex::new(LiveSupersedesInner::default()),
            cap: cap.max(1),
        }
    }

    /// Mark an id as superseded by the live stream. A backfill page skips
    /// inventory entries and removal ids for it. On overflow the oldest entry
    /// is dropped from the ring.
    ///
    /// No production path calls this, and adding one is not a matter of
    /// finding a convenient call site - see the type docs for what a
    /// sound record trigger has to prove.
    pub fn add(&self, id: ObjectId) {
        let mut g = self.inner.lock().expect("poisoned");
        if g.present.contains(&id) {
            return;
        }
        if g.order.len() >= self.cap
            && let Some(old) = g.order.pop_front()
        {
            g.present.remove(&old);
        }
        g.present.insert(id.clone());
        g.order.push_back(id);
    }

    /// True if the id has been superseded. Removes the entry on hit
    /// so the set drains as backfill walks past entries it can skip.
    ///
    /// O(1). Only `present` is touched; the id's slot in `order` is
    /// left behind as a tombstone rather than scanned out. Cold-start
    /// backfill calls this once per inventory entry, so scanning a
    /// ring that holds up to `LIVE_SUPERSEDES_DEFAULT_CAP` entries
    /// would make hydrating a large mailbox quadratic.
    ///
    /// Tombstones cannot cause a WRONG suppression - the outcome that
    /// would be worse than the duplicate this set exists to prevent.
    /// Suppression requires membership in `present`, and only `add`
    /// ever inserts there; a slot lingering in `order` grants nothing.
    /// The single behavioral consequence is in the other, safe
    /// direction: if an id is taken and then re-announced by the live
    /// stream, `order` holds two slots for it, and evicting the older
    /// one drops the live entry earlier than its ring position implies.
    /// That costs at most one suppression, i.e. one duplicate emit -
    /// which the cap already permits, since this set is an
    /// optimization and never a guarantee.
    #[must_use]
    pub fn take(&self, id: &ObjectId) -> bool {
        let mut g = self.inner.lock().expect("poisoned");
        g.present.remove(id)
    }

    /// Snapshot for tests.
    #[must_use]
    pub fn len(&self) -> usize {
        let g = self.inner.lock().expect("poisoned");
        g.present.len()
    }

    /// Convenience: true iff `len() == 0`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Slots currently held in the eviction ring, live plus tombstoned.
    /// Test-only: the ring is an implementation detail, but its size is
    /// the observable footprint of `take` not scanning it.
    #[cfg(test)]
    fn ring_len(&self) -> usize {
        let g = self.inner.lock().expect("poisoned");
        g.order.len()
    }
}

/// How far one partition walk has PUBLISHED, and whether anything it published
/// was degraded. Carried across calls of [`BackfillRunner::run_partition`] that
/// belong to the same walk, so a pause continues it instead of listing the
/// partition again; the default starts at the partition's beginning.
///
/// A page the runner still held when the walk stopped is not in here. The
/// degraded verdict is, because a continued stream knows nothing of what an
/// earlier one could not represent: without it the walk could report itself
/// clean, and its completion marker land while the page declaring the debt was
/// never acknowledged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkProgress {
    position: Option<bifrost_types::OpaqueProgressBytes>,
    items_done: u64,
    degraded: bool,
}

impl WalkProgress {
    /// A walk that continues after a stored, acknowledged row. The debt of its
    /// prefix reached the ledger with that row, so it is not degraded here.
    pub(crate) fn resuming(position: bifrost_types::OpaqueProgressBytes, items_done: u64) -> Self {
        Self {
            position: Some(position),
            items_done,
            degraded: false,
        }
    }
}

/// One partition's runner.
pub struct BackfillRunner;

/// Whether the ENCLOSING scope walk may ask for another partition.
///
/// A barrier is a property of the SCOPE, not of the partition that happened to
/// hit it: the region cannot be represented and cannot be replayed, so every
/// later partition or page window would carry a checkpoint that leaps over it.
/// Reporting the stop as a plain "this partition was incomplete" flag was not
/// enough - both orchestrator loops read that as a degraded partition and went
/// on to request the next one, recreating the silent-loss bug the barrier stop
/// exists to prevent one layer up. The verdict is therefore a `#[must_use]`
/// value produced by `ScopeWalkDriver::fold`, so a loop that folds an
/// outcome in cannot quietly discard the answer.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScopeWalkStep {
    /// Nothing blocked the scope; the next partition may be requested.
    RequestNextPartition,
    /// The scope stopped on ground it may not cross. No further partition or
    /// page window may be walked for this scope in this pass, and the
    /// completion marker must be withheld.
    StopScopeWalk,
}

/// Enumeration and coverage verdict for one partition pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PartitionVerdict {
    /// The provider declared no results beyond this partition.
    Exhausted { degraded: bool },
    /// The provider declared results beyond this partition.
    MoreBeyond { degraded: bool },
    /// The stream ended without a completion declaration.
    EndedUnannounced,
    /// An unreplayable coverage barrier forbids later partitions.
    StoppedAtBarrier,
}

impl PartitionVerdict {
    /// Whether this partition declared its end with all coverage accounted for.
    #[must_use]
    pub fn complete(self) -> bool {
        matches!(
            self,
            Self::Exhausted { degraded: false } | Self::MoreBeyond { degraded: false }
        )
    }
}

/// Outcome for one partition pass. Counts never imply exhaustion or coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackfillPartitionOutcome {
    /// Inventory entries and explicit removals before the supersedes filter,
    /// including those of the prefix a continued walk resumed after.
    pub seen: u64,
    /// Entries this call forwarded after filtering, excluding explicit
    /// removals.
    pub kept: u64,
    /// The sole enumeration and coverage verdict.
    pub verdict: PartitionVerdict,
}

impl BackfillRunner {
    /// Walk one inventory pass to completion. Forwards each `Batch`
    /// onto the per-account delivery as `Change::Inventory` entries and
    /// projected removals (skipping superseded ids), each page carrying a
    /// `BackfillCheckpoint`.
    /// Does NOT write to `CheckpointStore`: durable advance is
    /// consumer-ack-driven (see module docs). Checkpoint progress counts
    /// entries observed before filtering because it describes the
    /// inventory position, while the returned outcome reports observed
    /// entries and removals plus forwarded entries.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_partition(
        account: &dyn Account,
        scope: CursorScope,
        partition: InventoryPartition,
        live: &LiveSupersedes,
        envelope_version: bifrost_types::TraitEnvelopeVersion,
        publisher: &crate::delivery::PagePublisher,
        generation: crate::cursor::WalkGeneration,
        mut admission: Option<crate::engine::backfill_bound::BackfillAdmission<'_>>,
        walk_fence: crate::cursor::ScopeFence,
        // The mint position when this walk's backfill attempt began, so a
        // barrier from an attempt that settling a page loss replaced is
        // refused (see `WalkStamp`). `None` for a caller that tracks none.
        backfill_floor: Option<crate::cursor::ScopeFence>,
        // The scope's undelivered watermark when the WALK began, before its
        // first partition (`PendingCoverage::undelivered_watermark`). Every
        // page carries it in its receipt, and the ack writer neither writes
        // the page's row nor admits its proof once a page has been recorded
        // lost since: the acknowledging consumer may be one that never
        // received it. A caller driving several partitions as one walk passes
        // ONE reading for all of them, or a loss in an earlier window would be
        // adopted as the next window's baseline.
        undelivered_before: crate::cursor::UndeliveredMark,
        // Where this walk stands, updated as its pages are published. A caller
        // re-running an interrupted partition of the same walk passes it back.
        progress: &mut WalkProgress,
    ) -> Result<BackfillPartitionOutcome, Error> {
        if let Some(pass) = &admission
            && !publisher.shares_bound_ledger(pass.bound())
        {
            return Err(Error::Other("backfill bound ledger mismatch".into()));
        }
        let control = &publisher.control;
        let writer_tx = &publisher.writer;
        let delivery = &publisher.delivery;
        let _activity = control.begin_activity().ok_or(Error::Paused)?;
        let partition_key = partition_key(&partition);
        // Bound barrier batches and completion proofs to the partition requested.
        let requested = bifrost_types::CoverageDomain::for_partition(scope.clone(), &partition);
        // A walk with nothing to continue from starts over, count and verdict
        // included. An installed-view walk reads another enumeration than the
        // partition's, which no position belongs to.
        let installed_view = match &publisher.backfill_sighting_repair {
            Some(crate::delivery::BackfillSightingRepair::InstalledView(cursor)) => Some(cursor),
            _ => None,
        };
        if progress.position.is_none() || installed_view.is_some() {
            *progress = WalkProgress::default();
        }
        let mut resumed = progress.position.is_some();
        let mut stream = match (installed_view, progress.position.clone()) {
            (Some(cursor), _) => account.rebaseline_stream(cursor),
            (None, Some(position)) => {
                account.inventory_partition_resume(scope.clone(), partition.clone(), position)
            }
            (None, None) => account.inventory_partition_stream(scope.clone(), partition.clone()),
        };
        // The latest position the provider reported. A page is published with
        // it only once the next event arrived, so it never runs ahead of what
        // the page's acknowledgement vouches for; carrying an older one lists
        // ground again, which is safe.
        let mut position = progress.position.clone();
        let mut opened = false;
        let mut seen_total: u64 = progress.items_done;
        let mut kept_total: u64 = 0;
        let mut scope_walk = ScopeWalkStep::RequestNextPartition;
        let mut end = None;
        let mut walk = InventoryWalk::default();
        let stamp = crate::cursor::coverage::WalkStamp {
            scope: scope.clone(),
            fence: walk_fence,
            backfill_floor,
        };
        let mint = PageMint {
            scope: scope.clone(),
            partition: partition_key.clone(),
            envelope_version,
            generation,
            walk_fence,
            undelivered_before,
        };
        let mut held: Option<HeldPage> = None;
        // Every page of this pass is judged against `walk_fence`, the scope
        // fence the WALK started under, never against a reading taken here. A
        // reset that closes between the orchestrator's own fence check and this
        // pass's first page would otherwise be adopted as the pass's own
        // incarnation, and its pages would publish against rows the reset
        // deleted. The comparison is made under the coverage lock, atomically
        // with the mint (`publish_checkpoint_if_fence`), so a reset closing
        // inside a capacity wait or between two pages is refused alike.
        //
        // Each page is also admitted against the scope's lineage under that
        // lock, by the generation its own identity stamp names: a lineage
        // begin moves the walk fence, and a page whose selection names a
        // generation other than the lineage's (the folder renumbered under a
        // running walk) is refused with no progress, leaving the scope to the
        // establishment the changes drive will request.
        loop {
            // Cancellation is armed around the POLL and nowhere else.
            //
            // Not across the body: the page's registration and its broadcast
            // are one indivisible step, and stopping between them would mint a
            // publication no acknowledgement can ever retire. Everything the
            // previous page did - `walk.accept`, the publish pair, the
            // undelivered note and its retirement, the capacity wait, the
            // fence-guarded registration, barrier and debt recording - has
            // therefore completed before control returns here.
            //
            // The outcome is an ERROR rather than a partial
            // `BackfillPartitionOutcome`, which is what makes it safe: a
            // partial outcome must never be treated as completion, or the
            // orchestrator could write a completion sentinel that makes the next
            // attach skip the scope entirely. That is silent data
            // invisibility, not re-work. `Error::ShuttingDown` is a shape this
            // function already produces at the capacity wait, and the
            // orchestrator already routes it to `driver.fail()`, which
            // withholds the completion marker.
            //
            // Teardown belongs to the walk, independently of flow control.
            if let Some(pass) = &mut admission {
                let mut boundary = publisher.control.drive_boundary();
                tokio::select! {
                    biased;
                    () = publisher.shutdown.cancelled() => return Err(Error::ShuttingDown),
                    error = boundary.publication_interrupted() => return Err(error),
                    () = publisher.coverage.fence_moved(&scope, walk_fence) => return Err(Error::Superseded),
                    resumed = pass.resume() => resumed.map_err(capacity_error)?,
                }
                // A rebaseline sweep can begin while the permit was away. It
                // moves only the observation epoch, which the fence arm does
                // not see, and every page from here on would be refused.
                if !publisher
                    .coverage
                    .observation_is_current(&scope, walk_fence)
                {
                    return Err(Error::Superseded);
                }
            }
            let next = tokio::select! {
                biased;
                () = publisher.shutdown.cancelled() => return Err(Error::ShuttingDown),
                next = stream.next() => next,
            };
            let Some(event) = next else { break };
            match &event {
                bifrost_types::InventoryEvent::Position(reported) => {
                    position = Some(reported.clone());
                    opened = true;
                    continue;
                }
                // Nothing of the resumed stream was used, so the same call
                // walks the partition whole: a dead position costs a request,
                // never an attempt that fails on it again.
                bifrost_types::InventoryEvent::PositionRefused if resumed && !opened => {
                    tracing::info!(
                        target: "bifrost.sync.backfill",
                        scope = ?scope,
                        "the account cannot continue from the stored position; walking the \
                         partition from its start"
                    );
                    *progress = WalkProgress::default();
                    resumed = false;
                    position = None;
                    seen_total = 0;
                    stream = account.inventory_partition_stream(scope.clone(), partition.clone());
                    continue;
                }
                bifrost_types::InventoryEvent::PositionRefused => {
                    if let Some(page) = held.take() {
                        flush_debt(
                            page,
                            &mint,
                            publisher,
                            live,
                            &mut admission,
                            &mut walk,
                            progress,
                            position.take(),
                        )
                        .await;
                    }
                    let error = refused_mid_walk(&scope);
                    delivery.publish_terminated(EventScope::Cursor(scope.clone()), error.clone());
                    return Err(Error::Account(error));
                }
                bifrost_types::InventoryEvent::Batch(_) => opened = true,
                _ => {}
            }
            // Publish the held page before judging its successor, even
            // when the new batch breaks the provider contract.
            // A barrier must observe the last accepted checkpoint.
            if matches!(event, bifrost_types::InventoryEvent::Batch(_))
                && let Some(page) = held.take()
            {
                let kept = page
                    .publish(
                        &mint,
                        publisher,
                        live,
                        &mut admission,
                        &mut walk,
                        PageClaim::Debt,
                        progress,
                        position.clone(),
                    )
                    .await?;
                kept_total = kept_total.saturating_add(kept);
            }
            let page = match InventoryValidator::Partition(&requested).adapt(event, publisher) {
                Ok(Some(page)) => page,
                Ok(None) => continue,
                Err(error) => {
                    // A rejected completion or provider termination still
                    // owes the last data page, without proof of completion.
                    if let Some(page) = held.take() {
                        flush_debt(
                            page,
                            &mint,
                            publisher,
                            live,
                            &mut admission,
                            &mut walk,
                            progress,
                            position.take(),
                        )
                        .await;
                    }
                    if let Error::Account(error) = &error {
                        delivery
                            .publish_terminated(EventScope::Cursor(scope.clone()), error.clone());
                    }
                    return Err(error);
                }
            };
            match page {
                InventoryPage::Batch(mut batch) => {
                    let seen = u64::try_from(batch.items.len().saturating_add(batch.removed.len()))
                        .unwrap_or(u64::MAX);
                    seen_total = seen_total.saturating_add(seen);
                    publisher
                        .coverage
                        .note_backfill_progress(&scope, seen_total);
                    // Keep the filtered page through lookahead. A consumed
                    // suppression cannot be recovered from the live set.
                    filter_inventory_supersedes(&mut batch.items, &mut batch.removed, live);
                    // Validate removal projection before persisting a barrier. An
                    // enterprise user must not be blocked on a page whose
                    // removals the engine could never deliver. Projection is
                    // scope-only, so one removal validates the entire page.
                    if let Err(error) =
                        crate::inventory_walk::removals(&scope, batch.removed.first())
                    {
                        delivery
                            .publish_terminated(EventScope::Cursor(scope.clone()), error.clone());
                        return Err(Error::Account(error));
                    }
                    // Judging a barrier waits on the local writer, which can
                    // stall: provider capacity is handed back first, and the
                    // next poll's resume reacquires it.
                    if batch.coverage.has_barrier() {
                        release(&mut admission);
                    }
                    let verdict = walk
                        .judge(&batch.coverage, publisher, generation, &stamp)
                        .await?;
                    if verdict == PageVerdict::Stop {
                        let reservation =
                            reserve_page(publisher, &scope, walk_fence, &mut admission).await?;
                        arm_sighting_repair(publisher, &mint, !batch.items.is_empty()).await?;
                        match publisher.publish_inventory(
                            reservation,
                            &scope,
                            &batch,
                            &batch.items,
                            &batch.removed,
                            None,
                            generation,
                            walk_fence,
                            batch.identity.as_ref(),
                            PageClaim::Debt,
                            None,
                        )? {
                            InventoryPublication::Refused(claim) => {
                                release(&mut admission);
                                record_refused_debt(publisher, claim).await;
                                return Err(Error::Superseded);
                            }
                            InventoryPublication::LedgerMismatch(claim) => {
                                release(&mut admission);
                                record_refused_debt(publisher, claim).await;
                                return Err(Error::DeliveryLedgerMismatch);
                            }
                            // A barrier never completes the scope, including when
                            // its advisory data reached no numbered subscriber.
                            InventoryPublication::Published | InventoryPublication::Undelivered => {
                            }
                        }
                        walk.warn_coverage(delivery, &scope, &batch.coverage, verdict, false);
                        return Ok(BackfillPartitionOutcome {
                            seen: seen_total,
                            kept: kept_total.saturating_add(
                                u64::try_from(batch.items.len()).unwrap_or(u64::MAX),
                            ),
                            verdict: PartitionVerdict::StoppedAtBarrier,
                        });
                    }
                    walk.warn_coverage(delivery, &scope, &batch.coverage, verdict, false);
                    // The page is HELD rather than published: only the walk's
                    // completion knows whether it was the last data page, and
                    // the last one carries the completion's report as the
                    // walk's proof. A page published at once could only ever
                    // carry debt, and a separate proof-only publication after
                    // the last page would let a receiver that never saw that
                    // page acknowledge the proof. Its seen count is taken now,
                    // so its checkpoint names this page's position.
                    held = Some(HeldPage { batch, seen_total });
                }
                InventoryPage::Done(completion, extent) => {
                    end = Some(completion.end);
                    // A barrier in the completion records the last ACCEPTED
                    // checkpoint as its resume point, so the held page is
                    // accepted (published debt-only) before it is judged. Only
                    // a completion without a barrier can prove, and judging
                    // one cannot stop the walk.
                    if completion.coverage.has_barrier()
                        && let Some(page) = held.take()
                    {
                        let kept = page
                            .publish(
                                &mint,
                                publisher,
                                live,
                                &mut admission,
                                &mut walk,
                                PageClaim::Debt,
                                progress,
                                position.clone(),
                            )
                            .await?;
                        kept_total = kept_total.saturating_add(kept);
                    }
                    if completion.coverage.has_barrier() {
                        release(&mut admission);
                    }
                    let verdict = walk
                        .judge(&completion.coverage, publisher, generation, &stamp)
                        .await?;
                    walk.warn_coverage(delivery, &scope, &completion.coverage, verdict, true);
                    if verdict == PageVerdict::Stop {
                        scope_walk = ScopeWalkStep::StopScopeWalk;
                        break;
                    }
                    // An empty but verified extent can clear a barrier too:
                    // users expect an emptied folder to finish syncing.
                    // Send a terminal proof carrier through the same ack path
                    // as a data page, preserving selection and delivery fences.
                    // A continued walk with nothing left to list sends one too.
                    // It carries no proof, but its row records that the walk
                    // reached the end, which is what lets the next one start
                    // over for debt only a covering walk can close.
                    if held.is_none()
                        && (resumed
                            || completion.coverage.is_complete()
                                && extent == super::extent::TerminalExtent::Proves)
                    {
                        held = Some(HeldPage {
                            batch: bifrost_types::InventoryBatch {
                                items: Vec::new(),
                                removed: Vec::new(),
                                page_boundary: bifrost_types::PageBoundary::Final,
                                server_latency: std::time::Duration::ZERO,
                                bytes_in: 0,
                                checkpoint: bifrost_types::PageCheckpoint::None,
                                coverage: completion.coverage.clone(),
                                identity: completion.identity.clone(),
                            },
                            seen_total,
                        });
                    }
                    // Wider completions ride the last data page debt-only, and
                    // so does a continued walk's: its report names the whole
                    // partition while it walked only what follows its position,
                    // and debt behind that position was not looked at again.
                    if let Some(page) = held.take() {
                        let claim = if resumed {
                            PageClaim::TerminalDebt(&completion.coverage)
                        } else if extent == super::extent::TerminalExtent::Proves {
                            PageClaim::Terminal(&completion.coverage)
                        } else {
                            tracing::warn!(
                                target: "bifrost.sync.backfill",
                                scope = ?scope,
                                "a backfill partition's completion names more than the \
                                 partition walked; its window closes but proves nothing"
                            );
                            PageClaim::TerminalDebt(&completion.coverage)
                        };
                        let kept = page
                            .publish(
                                &mint,
                                publisher,
                                live,
                                &mut admission,
                                &mut walk,
                                claim,
                                progress,
                                position.clone(),
                            )
                            .await?;
                        kept_total = kept_total.saturating_add(kept);
                    }
                    if !completion.coverage.is_complete() && !verdict.crossed() {
                        // The terminal summary has no checkpoint of its own to
                        // ride, so its obligations reach the ledger directly -
                        // as DEBT ONLY, never proof. Both current providers
                        // make this report cumulative with the final page, so
                        // in practice this is usually a re-assertion of what a
                        // page claim already carried; re-raising an obligation
                        // is idempotent and preserves its history. Relying on
                        // that cumulativeness instead would be an assumption
                        // about every future provider.
                        {
                            // The walk polls no further: no provider capacity
                            // is held across this writer wait.
                            release(&mut admission);
                            // A store refusal stays retained by the writer. Channel
                            // loss is teardown, rather than another store failure.
                            if let Ok(Err(error)) = writer_tx
                                .record_debt(completion.coverage.clone(), generation)
                                .await
                            {
                                tracing::warn!(error = %error, "could not persist terminal inventory debt");
                            }
                        }
                    }
                    break;
                }
            }
        }
        // A stream that ended without `Done` still owes its last page.
        if let Some(page) = held.take() {
            let kept = page
                .publish(
                    &mint,
                    publisher,
                    live,
                    &mut admission,
                    &mut walk,
                    PageClaim::Debt,
                    progress,
                    position,
                )
                .await?;
            kept_total = kept_total.saturating_add(kept);
        }
        let degraded = walk.degraded() || progress.degraded;
        // Every completion sets `end` before its `break`, so `None` here means
        // the stream ended with neither `Done` nor `Terminated`. Nothing proved
        // how far the enumeration got, so the partition is incomplete whatever
        // the plan: a fixed plan used to read this as complete and write the
        // scope's completion marker over ground nothing covered, which made the
        // next attach skip the walk for good.
        if end.is_none() {
            delivery.publish_warning(
                EventScope::Cursor(scope.clone()),
                crate::inventory_walk::unannounced_end_warning(),
            );
        }
        Ok(BackfillPartitionOutcome {
            seen: seen_total,
            kept: kept_total,
            verdict: if scope_walk == ScopeWalkStep::StopScopeWalk {
                // A terminal barrier can also declare exhaustion. The barrier
                // takes precedence: no later checkpoint may cross that region.
                PartitionVerdict::StoppedAtBarrier
            } else {
                match end {
                    Some(bifrost_types::PartitionEnd::Exhausted) => {
                        PartitionVerdict::Exhausted { degraded }
                    }
                    Some(_) => PartitionVerdict::MoreBeyond { degraded },
                    None => PartitionVerdict::EndedUnannounced,
                }
            },
        })
    }
}

/// What every page of one partition pass is minted and published under.
struct PageMint {
    scope: CursorScope,
    partition: bifrost_types::Partition,
    envelope_version: bifrost_types::TraitEnvelopeVersion,
    generation: crate::cursor::WalkGeneration,
    walk_fence: crate::cursor::ScopeFence,
    undelivered_before: crate::cursor::UndeliveredMark,
}

/// A judged, accepted-for-delivery page waiting to learn whether it is the
/// walk's last.
struct HeldPage {
    batch: bifrost_types::InventoryBatch,
    /// Entries observed up to and including this page.
    seen_total: u64,
}

impl HeldPage {
    /// Forward the page as a synthetic Batch carrying a BackfillCheckpoint.
    /// Durable persistence awaits the consumer ack (see module docs); the
    /// runner never writes to CheckpointStore.
    #[allow(clippy::too_many_arguments)]
    async fn publish(
        mut self,
        mint: &PageMint,
        publisher: &crate::delivery::PagePublisher,
        live: &LiveSupersedes,
        admission: &mut Option<crate::engine::backfill_bound::BackfillAdmission<'_>>,
        walk: &mut InventoryWalk,
        claim: PageClaim<'_>,
        progress: &mut WalkProgress,
        // Where the provider can continue after this page, as last reported.
        position: Option<bifrost_types::OpaqueProgressBytes>,
    ) -> Result<u64, Error> {
        // FLOW CONTROL, and it belongs exactly here: after the page has been
        // read off the provider stream and BEFORE it is registered. Parking
        // here stops the stream being polled again, so the account is not
        // asked for the next page while `lane_capacity` are unanswered. The
        // held page adds one page of lookahead per running partition, never
        // an unbounded one: the stream is not polled again until this returns.
        //
        // Before the registration and not after, because the registration IS
        // the capacity: waiting afterwards would be waiting on a bound this
        // page has already consumed. The wait also hands the account's
        // scheduler admission back for its duration, so a parked cold start is
        // not sitting on the permit polling needs.
        if let Some(pass) = admission.take() {
            *admission = Some(pass.wait_for_capacity().await.map_err(capacity_error)?);
        }
        // Only survivors can be superseded while the page waits.
        filter_inventory_supersedes(&mut self.batch.items, &mut self.batch.removed, live);
        // Persist the repair for the provider sighting before taking any
        // delivery capacity. Outlook users expect other folders to keep
        // publishing while a local store write is blocked. A later refusal
        // can leave a conservative sweep owed: the provider did see the
        // object, and neither the demand nor the sweep asserts it was sent.
        if publisher.backfill_sighting_repair.is_some() && !self.batch.items.is_empty() {
            release(admission);
        }
        if let Err(error) = arm_sighting_repair(publisher, mint, !self.batch.items.is_empty()).await
        {
            release(admission);
            record_refused_debt(
                publisher,
                claim.coverage_claim(&self.batch.coverage, mint.generation),
            )
            .await;
            return Err(error);
        }
        let reservation =
            match reserve_page(publisher, &mint.scope, mint.walk_fence, admission).await {
                Ok(reservation) => reservation,
                Err(Error::Superseded) => {
                    release(admission);
                    record_refused_debt(
                        publisher,
                        claim.coverage_claim(&self.batch.coverage, mint.generation),
                    )
                    .await;
                    return Err(Error::Superseded);
                }
                Err(error) => return Err(error),
            };
        // Only the page carrying the completion's report was the partition's
        // last: it alone closes the window for a positional resume (see
        // `WindowMark`). The barrier and failure paths publish debt-only, and
        // their rows resume at the window's start.
        let closes_window = claim.closes_window();
        let bf = BackfillCheckpoint {
            scope: mint.scope.clone(),
            partition: mint.partition.clone(),
            progress_marker: Some(crate::backfill::partitioner::WindowMark::marker_at(
                closes_window,
                position.as_ref(),
            )),
            progress: BackfillProgress {
                items_done: self.seen_total,
                items_estimated: None,
            },
            envelope_version: mint.envelope_version,
        };
        // Accept only the minted positional checkpoint; the publisher
        // registers it and its claim in one transition.
        let expected = Checkpoint::Backfill(bf);
        walk.accept(Some(expected.clone()));
        let refused = match publisher.publish_inventory(
            reservation,
            &mint.scope,
            &self.batch,
            &self.batch.items,
            &self.batch.removed,
            Some(expected),
            mint.generation,
            mint.walk_fence,
            self.batch.identity.as_ref(),
            claim,
            Some(mint.undelivered_before),
        )? {
            InventoryPublication::Published | InventoryPublication::Undelivered => None,
            InventoryPublication::Refused(claim) => Some((claim, Error::Superseded)),
            // A wiring fault: the walk stops rather than pulling page after
            // page into a foreign gate.
            InventoryPublication::LedgerMismatch(claim) => {
                Some((claim, Error::DeliveryLedgerMismatch))
            }
        };
        if let Some((claim, error)) = refused {
            release(admission);
            record_refused_debt(publisher, claim).await;
            return Err(error);
        }
        *progress = WalkProgress {
            position,
            items_done: self.seen_total,
            degraded: progress.degraded || walk.degraded(),
        };
        Ok(u64::try_from(self.batch.items.len()).unwrap_or(u64::MAX))
    }
}

/// A snapshot diff can omit an item created and deleted since its baseline.
/// Persist the obligation before exposing that sighting. A sweep starting
/// before the send changes the observation fence, so the page is refused
/// even after End. Outlook users expect the deletion to remove the sighting.
async fn arm_sighting_repair(
    publisher: &crate::delivery::PagePublisher,
    mint: &PageMint,
    has_entries: bool,
) -> Result<(), Error> {
    if publisher.backfill_sighting_repair.is_some() && has_entries {
        publisher
            .writer
            .ensure_rebaseline_demand(
                mint.scope.clone(),
                mint.walk_fence,
                crate::RebaselineReason::InventorySighting,
                None,
            )
            .await?;
    }
    Ok(())
}

async fn record_refused_debt(
    publisher: &crate::delivery::PagePublisher,
    claim: crate::cursor::CoverageClaim,
) {
    if let Err(error) =
        crate::inventory_walk::record_refused_debt(Some(&publisher.writer), claim).await
    {
        tracing::warn!(%error, "could not record refused page debt");
    }
}

/// Hand the pass's scheduler permit back before a local writer request. The
/// permit is for provider work; a stalled checkpoint store must not hold the
/// capacity other sync work (a recovery on the last permit) needs. The next
/// provider poll's `resume` reacquires it.
fn release(admission: &mut Option<crate::engine::backfill_bound::BackfillAdmission<'_>>) {
    if let Some(pass) = admission {
        pass.release();
    }
}

fn capacity_error(error: crate::engine::backfill_bound::WaitFailed) -> Error {
    match error {
        crate::engine::backfill_bound::WaitFailed::ShuttingDown => Error::ShuttingDown,
        crate::engine::backfill_bound::WaitFailed::Refused(error) => error,
    }
}

async fn reserve_page(
    publisher: &crate::delivery::PagePublisher,
    scope: &CursorScope,
    fence: crate::cursor::ScopeFence,
    admission: &mut Option<crate::engine::backfill_bound::BackfillAdmission<'_>>,
) -> Result<crate::delivery::DeliveryReservation, Error> {
    publisher
        .reserve_page(scope, fence, || {
            if let Some(pass) = admission {
                pass.release();
            }
        })
        .await
}

/// Publish a held page debt-only on a path that is already failing the
/// partition with its own error, which is the one reported. A refused flush
/// leaves the attempt incomplete, and the partition is re-walked.
#[allow(clippy::too_many_arguments)]
async fn flush_debt(
    page: HeldPage,
    mint: &PageMint,
    publisher: &crate::delivery::PagePublisher,
    live: &LiveSupersedes,
    admission: &mut Option<crate::engine::backfill_bound::BackfillAdmission<'_>>,
    walk: &mut InventoryWalk,
    progress: &mut WalkProgress,
    position: Option<bifrost_types::OpaqueProgressBytes>,
) {
    if let Err(error) = page
        .publish(
            mint,
            publisher,
            live,
            admission,
            walk,
            PageClaim::Debt,
            progress,
            position,
        )
        .await
    {
        tracing::warn!(%error, "could not publish the held inventory page");
    }
}

/// `PositionRefused` answers a resume before anything else is sent. Anywhere
/// else it would leave it open which pages of the stream still stand.
fn refused_mid_walk(scope: &CursorScope) -> bifrost_types::AccountError {
    bifrost_types::AccountErrorBuilder::new(bifrost_types::PrimaryCause::Internal(
        bifrost_types::InternalCause::new(
            bifrost_types::InternalErrorKind::AccountContract,
            Some(bifrost_types::DiagnosticText::support_only(
                "an inventory stream refused a position it was not opened with",
            )),
        ),
    ))
    .operation(bifrost_types::AccountOperation::SyncInventory)
    .scope(bifrost_types::ErrorScope::Cursor(scope.clone()))
    .try_build()
    .expect("valid inventory contract error")
}

fn filter_inventory_supersedes(
    items: &mut Vec<InventoryEntry>,
    removed: &mut Vec<ObjectId>,
    live: &LiveSupersedes,
) {
    if live.is_empty() {
        return;
    }

    // A live re-add supersedes every stale inventory observation of its id,
    // including a tombstone. Forwarding that removal after the re-add could
    // erase the object the live event just restored.
    let mut superseded = HashSet::new();
    for id in items.iter().map(|entry| &entry.id).chain(removed.iter()) {
        if !superseded.contains(id) && live.take(id) {
            superseded.insert(id.clone());
        }
    }

    if !superseded.is_empty() {
        items.retain(|entry| !superseded.contains(&entry.id));
        removed.retain(|id| !superseded.contains(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bifrost_types::{Fingerprint, InventoryEntry, ObjectId, ServerVersion};
    use std::sync::Arc;

    fn entry(id: &str) -> InventoryEntry {
        InventoryEntry {
            id: ObjectId(id.into()),
            memberships: Vec::new(),
            blob_id: None,
            fingerprint: Fingerprint {
                server_version: ServerVersion::Unavailable,
                size: None,
                flags_hash: bifrost_types::canonical_flags_hash(std::iter::empty::<&str>()),
            },
            thread_id: None,
            message_id: None,
            references: Vec::new(),
            in_reply_to: None,
        }
    }

    /// Every page the runner mints carries the walk's starting watermark in its
    /// receipt: that reading is what the ack writer compares to refuse a row
    /// and a proof once a page of the walk was lost. A page without it would be
    /// acknowledged as a whole walk whatever was lost before it.
    ///
    /// Ablation: publishing with `None` instead of the mint's reading.
    #[tokio::test]
    async fn every_page_carries_the_walks_starting_watermark() {
        use bifrost_types::{
            CoverageDomain, InventoryBatch, InventoryCompletion, InventoryCoverageReport,
            InventoryEvent, PageBoundary, PageCheckpoint, PartitionEnd,
        };
        let scope = CursorScope::Account;
        let coverage = Arc::new(crate::cursor::PendingCoverage::new());
        let (boundary, _view) = crate::cancel::Boundary::new();
        let (priority, _p) = tokio::sync::watch::channel(bifrost_types::Priority::Normal);
        let (bandwidth, _b) = tokio::sync::watch::channel(None);
        let control = crate::control::SyncControl::new_with_publications(
            bifrost_types::AccountId("walk-watermark".into()),
            boundary,
            priority,
            bandwidth,
            Arc::clone(&coverage),
        );
        let delivery = Arc::new(crate::delivery::ChangeDelivery::with_ring_capacity(8));
        let _rx = delivery.observe();
        let mut receiver = delivery.subscribe(control.clone());
        let publisher = crate::delivery::PagePublisher::new(
            Arc::clone(&delivery),
            control,
            crate::engine::writer::WriterHandle::closed(),
            tokio_util::sync::CancellationToken::new(),
        );
        let clean = InventoryCoverageReport::complete(CoverageDomain::full(scope.clone()));
        let page = |id: &str| {
            InventoryEvent::Batch(InventoryBatch {
                items: vec![entry(id)],
                removed: Vec::new(),
                page_boundary: PageBoundary::Page,
                server_latency: std::time::Duration::ZERO,
                bytes_in: 0,
                checkpoint: PageCheckpoint::None,
                coverage: clean.clone(),
                identity: None,
            })
        };
        let events = Arc::new(Mutex::new(Some(vec![
            page("a"),
            page("b"),
            InventoryEvent::Done(InventoryCompletion::complete(
                CoverageDomain::full(scope.clone()),
                None,
                PartitionEnd::Exhausted,
            )),
        ])));
        let mut account = crate::test_common::StubAccount::new(vec![scope.clone()]);
        account.partition_hook = Some(Arc::new(move |_, _| {
            events.lock().expect("events").take().expect("one walk")
        }));
        // A reading other than the initial one, so a missing stamp cannot
        // compare equal by accident.
        coverage.note_undelivered(&scope, 1);
        let at_start = coverage.undelivered_watermark(&scope);
        BackfillRunner::run_partition(
            &account,
            scope.clone(),
            InventoryPartition::Full,
            &LiveSupersedes::new(),
            bifrost_types::TraitEnvelopeVersion::new(1),
            &publisher,
            coverage.next_generation(),
            None,
            coverage.scope_fence(&scope),
            None,
            at_start,
            &mut WalkProgress::default(),
        )
        .await
        .expect("the partition runs");
        let mut pages = 0;
        while let Ok(event) = receiver.try_recv() {
            if let Some(token) = event.ack_token() {
                pages += 1;
                assert_eq!(coverage.walk_watermark(token), Some(at_start));
            }
        }
        assert_eq!(pages, 2);
    }

    /// Two calls of one walk, as a pause makes them. The first page declares an
    /// unreadable object and the connection then drops. The second call
    /// continues after it, and its stream knows nothing of the object, so the
    /// walk's own verdict has to survive: a clean one would publish the
    /// completion marker while the page declaring the debt may never be
    /// acknowledged. Nor does the continued part prove the partition its
    /// completion names.
    ///
    /// Ablations: dropping `degraded` from `WalkProgress` reports the second
    /// call clean; claiming `Terminal` for a resumed walk makes it prove.
    #[tokio::test]
    async fn a_continued_walk_keeps_its_verdict_and_proves_nothing() {
        use bifrost_types::{
            CoverageDomain, InventoryBatch, InventoryCompletion, InventoryCoverageReport,
            InventoryEvent, InventoryObligation, OpaqueProgressBytes, PageBoundary, PageCheckpoint,
            PartitionEnd,
        };
        let scope = CursorScope::Account;
        let coverage = Arc::new(crate::cursor::PendingCoverage::new());
        let (boundary, _view) = crate::cancel::Boundary::new();
        let (priority, _p) = tokio::sync::watch::channel(bifrost_types::Priority::Normal);
        let (bandwidth, _b) = tokio::sync::watch::channel(None);
        let control = crate::control::SyncControl::new_with_publications(
            bifrost_types::AccountId("continued".into()),
            boundary,
            priority,
            bandwidth,
            Arc::clone(&coverage),
        );
        let delivery = Arc::new(crate::delivery::ChangeDelivery::with_ring_capacity(8));
        let mut receiver = delivery.subscribe(control.clone());
        let publisher = crate::delivery::PagePublisher::new(
            Arc::clone(&delivery),
            control,
            crate::engine::writer::WriterHandle::closed(),
            tokio_util::sync::CancellationToken::new(),
        );
        let clean = InventoryCoverageReport::complete(CoverageDomain::full(scope.clone()));
        let page = |id: &str, coverage: InventoryCoverageReport| {
            InventoryEvent::Batch(InventoryBatch {
                items: vec![entry(id)],
                removed: Vec::new(),
                page_boundary: PageBoundary::Page,
                server_latency: std::time::Duration::ZERO,
                bytes_in: 0,
                checkpoint: PageCheckpoint::None,
                coverage,
                identity: None,
            })
        };
        let owing = InventoryCoverageReport::degraded(
            CoverageDomain::full(scope.clone()),
            vec![InventoryObligation::Object {
                key: bifrost_types::ObligationKey(b"x".to_vec()),
                id: ObjectId("x".into()),
                error: crate::test_common::close_refused(),
                repair: Vec::new(),
            }],
        );
        let first = vec![
            page("a", owing),
            InventoryEvent::Position(OpaqueProgressBytes(b"A".to_vec())),
            InventoryEvent::Terminated(crate::test_common::close_refused()),
        ];
        let rest = vec![
            page("b", clean.clone()),
            InventoryEvent::Done(InventoryCompletion::complete(
                CoverageDomain::full(scope.clone()),
                None,
                PartitionEnd::Exhausted,
            )),
        ];
        let mut account = crate::test_common::StubAccount::new(vec![scope.clone()]);
        account.partition_hook = Some(Arc::new(move |_, _| first.clone()));
        account.partition_resume_hook = Some(Arc::new(move |_| rest.clone()));
        let mut progress = WalkProgress::default();
        let mut outcomes = Vec::new();
        for _ in 0..2 {
            outcomes.push(
                BackfillRunner::run_partition(
                    &account,
                    scope.clone(),
                    InventoryPartition::Full,
                    &LiveSupersedes::new(),
                    bifrost_types::TraitEnvelopeVersion::new(1),
                    &publisher,
                    coverage.next_generation(),
                    None,
                    coverage.scope_fence(&scope),
                    None,
                    coverage.undelivered_watermark(&scope),
                    &mut progress,
                )
                .await,
            );
        }
        assert!(outcomes[0].is_err());
        assert_eq!(
            *account.resumed_from.lock().unwrap(),
            [OpaqueProgressBytes(b"A".to_vec())]
        );
        let outcome = outcomes[1].as_ref().expect("the walk ends");
        assert_eq!(
            outcome.verdict,
            PartitionVerdict::Exhausted { degraded: true }
        );
        assert_eq!(outcome.seen, 2);
        let mut last = None;
        while let Ok(event) = receiver.try_recv() {
            last = event.ack_token().cloned().or(last);
        }
        let crate::cursor::ClaimLookup::Apply(claim) = coverage.claim(last.expect("a page")) else {
            panic!("the last page's claim is outstanding");
        };
        assert!(!claim.proves());

        // With nothing left to list, the end still leaves a closed row.
        account.partition_resume_hook = Some(Arc::new({
            let scope = scope.clone();
            move |_| {
                vec![InventoryEvent::Done(InventoryCompletion::complete(
                    CoverageDomain::full(scope.clone()),
                    None,
                    PartitionEnd::Exhausted,
                ))]
            }
        }));
        let mut progress = WalkProgress::resuming(OpaqueProgressBytes(b"end".to_vec()), 2);
        BackfillRunner::run_partition(
            &account,
            scope.clone(),
            InventoryPartition::Full,
            &LiveSupersedes::new(),
            bifrost_types::TraitEnvelopeVersion::new(1),
            &publisher,
            coverage.next_generation(),
            None,
            coverage.scope_fence(&scope),
            None,
            coverage.undelivered_watermark(&scope),
            &mut progress,
        )
        .await
        .expect("the walk ends");
        let event = receiver.try_recv().expect("the end is published");
        let Some(Checkpoint::Backfill(row)) = &event.checkpoint else {
            panic!("a row closes the window: {event:?}");
        };
        assert_eq!(
            crate::backfill::partitioner::WindowMark::of(row.progress_marker.as_ref()),
            crate::backfill::partitioner::WindowMark::Closed
        );
    }

    #[tokio::test]
    async fn a_sighting_demand_wait_leaves_delivery_capacity_free() {
        use crate::engine::writer::{WriterHandle, WriterRequest};
        use bifrost_types::{
            CoverageDomain, InventoryBatch, InventoryCoverageReport, PageBoundary, PageCheckpoint,
        };

        let scope = CursorScope::Account;
        let coverage = Arc::new(crate::cursor::PendingCoverage::new());
        let (boundary, _) = crate::cancel::Boundary::new();
        let (priority, _) = tokio::sync::watch::channel(bifrost_types::Priority::Normal);
        let (bandwidth, _) = tokio::sync::watch::channel(None);
        let control = crate::control::SyncControl::new_with_publications(
            bifrost_types::AccountId("sighting-capacity".into()),
            boundary,
            priority,
            bandwidth,
            Arc::clone(&coverage),
        );
        let delivery = Arc::new(crate::delivery::ChangeDelivery::with_capacities(1, 1));
        let mut receiver = delivery.subscribe(control.clone());
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut publisher = crate::delivery::PagePublisher::new(
            Arc::clone(&delivery),
            control,
            WriterHandle::new(tx),
            tokio_util::sync::CancellationToken::new(),
        );
        publisher.backfill_sighting_repair = Some(crate::delivery::BackfillSightingRepair::Scope);
        let page = HeldPage {
            batch: InventoryBatch {
                items: vec![entry("sighting")],
                removed: Vec::new(),
                page_boundary: PageBoundary::Page,
                server_latency: std::time::Duration::ZERO,
                bytes_in: 0,
                checkpoint: PageCheckpoint::None,
                coverage: InventoryCoverageReport::complete(CoverageDomain::full(scope.clone())),
                identity: None,
            },
            seen_total: 1,
        };
        let mint = PageMint {
            partition: partition_key(&InventoryPartition::Full),
            envelope_version: bifrost_types::TraitEnvelopeVersion::new(1),
            generation: coverage.next_generation(),
            walk_fence: coverage.scope_fence(&scope),
            undelivered_before: coverage.undelivered_watermark(&scope),
            scope,
        };
        let live = LiveSupersedes::new();
        let mut admission = None;
        let mut walk = InventoryWalk::default();
        let mut progress = WalkProgress::default();
        let publish = page.publish(
            &mint,
            &publisher,
            &live,
            &mut admission,
            &mut walk,
            PageClaim::Debt,
            &mut progress,
            None,
        );
        tokio::pin!(publish);
        let request = tokio::select! {
            result = &mut publish => panic!("page finished before writer reply: {result:?}"),
            request = rx.recv() => request.expect("request"),
        };
        let WriterRequest::EnsureRebaselineDemand { done, .. } = request else {
            panic!("expected sighting demand, got {request:?}");
        };
        let reservation = delivery.try_reserve().expect("the only slot is still free");
        done.send(Ok(())).expect("publisher waiting");
        assert!(futures::poll!(&mut publish).is_pending());
        drop(reservation);
        publish
            .await
            .expect("page publishes after capacity returns");
        assert!(
            receiver
                .try_recv()
                .expect("published page")
                .ack_token()
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_barrier_page_under_a_moved_fence_is_not_forwarded() {
        use bifrost_types::{
            CoverageDomain, InventoryBatch, InventoryCoverageReport, InventoryEvent,
            InventoryObligation, ObligationKey, PageBoundary, PageCheckpoint, RegionRecovery,
        };
        let scope = CursorScope::Account;
        let coverage = Arc::new(crate::cursor::PendingCoverage::new());
        let (boundary, _view) = crate::cancel::Boundary::new();
        let (priority, _p) = tokio::sync::watch::channel(bifrost_types::Priority::Normal);
        let (bandwidth, _b) = tokio::sync::watch::channel(None);
        let control = crate::control::SyncControl::new_with_publications(
            bifrost_types::AccountId("barrier-fence".into()),
            boundary,
            priority,
            bandwidth,
            Arc::clone(&coverage),
        );
        let delivery = Arc::new(crate::delivery::ChangeDelivery::with_ring_capacity(4));
        let mut rx = delivery.observe();
        let publisher = crate::delivery::PagePublisher::new(
            delivery,
            control,
            crate::engine::writer::WriterHandle::closed(),
            tokio_util::sync::CancellationToken::new(),
        );
        let events = Arc::new(Mutex::new(Some(vec![InventoryEvent::Batch(
            InventoryBatch {
                items: vec![entry("old-incarnation")],
                removed: Vec::new(),
                page_boundary: PageBoundary::Page,
                server_latency: std::time::Duration::ZERO,
                bytes_in: 0,
                checkpoint: PageCheckpoint::Withheld(None),
                coverage: InventoryCoverageReport::degraded(
                    CoverageDomain::full(scope.clone()),
                    vec![InventoryObligation::Region {
                        key: ObligationKey(b"blocked".to_vec()),
                        failure_label: "blocked".into(),
                        error: crate::test_common::close_refused(),
                        recovery: RegionRecovery::barrier(),
                    }],
                ),
                identity: None,
            },
        )])));
        let mut account = crate::test_common::StubAccount::new(vec![scope.clone()]);
        account.partition_hook = Some(Arc::new(move |_, _| {
            events.lock().expect("events").take().expect("one walk")
        }));
        let fence = coverage.scope_fence(&scope);
        coverage.raise_scope_fence(&scope);
        let undelivered = coverage.undelivered_watermark(&scope);
        let outcome = BackfillRunner::run_partition(
            &account,
            scope,
            InventoryPartition::Full,
            &LiveSupersedes::new(),
            bifrost_types::TraitEnvelopeVersion::new(1),
            &publisher,
            coverage.next_generation(),
            None,
            fence,
            None,
            undelivered,
            &mut WalkProgress::default(),
        )
        .await;
        assert!(matches!(outcome, Err(Error::Superseded)), "{outcome:?}");
        assert!(
            rx.try_recv().is_err(),
            "a stale barrier page must not be sent"
        );
    }

    fn inbox() -> CursorScope {
        CursorScope::Folder(bifrost_types::FolderId("inbox".into()))
    }

    fn folder_page(
        coverage: bifrost_types::InventoryCoverageReport,
    ) -> bifrost_types::InventoryBatch {
        let mut page = bifrost_types::InventoryBatch::try_new(
            vec![entry("stale"), entry("current")],
            bifrost_types::PageBoundary::Page,
            std::time::Duration::ZERO,
            0,
            None,
            coverage,
        )
        .expect("valid page");
        page.removed.push(ObjectId("stale".into()));
        page
    }

    async fn run_folder_page(
        page: bifrost_types::InventoryBatch,
        live: &LiveSupersedes,
    ) -> (
        Result<BackfillPartitionOutcome, Error>,
        crate::delivery::ChangesReceiver,
        crate::cursor::DebtLedger,
    ) {
        use bifrost_types::{CoverageDomain, InventoryCompletion, InventoryEvent, PartitionEnd};
        let control = crate::delivery::tests::lag_test_control();
        let coverage = control.publication_ledger();
        let (writer, task) = crate::engine::writer::WriterHandle::spawn(
            control.account().clone(),
            Arc::new(crate::cursor::InMemoryCheckpointStore::new()),
            control.clone(),
            8,
        );
        let delivery = Arc::new(crate::delivery::ChangeDelivery::with_ring_capacity(4));
        let receiver = delivery.observe();
        let publisher = crate::delivery::PagePublisher::new(
            delivery,
            control,
            writer,
            tokio_util::sync::CancellationToken::new(),
        );
        let mut account = crate::test_common::StubAccount::new(vec![inbox()]);
        account.partition_hook = Some(Arc::new(move |scope, _| {
            vec![
                InventoryEvent::Batch(page.clone()),
                InventoryEvent::Done(InventoryCompletion::complete(
                    CoverageDomain::full(scope.clone()),
                    None,
                    PartitionEnd::Exhausted,
                )),
            ]
        }));
        let result = BackfillRunner::run_partition(
            &account,
            inbox(),
            InventoryPartition::Full,
            live,
            bifrost_types::TraitEnvelopeVersion::new(1),
            &publisher,
            coverage.next_generation(),
            None,
            coverage.scope_fence(&inbox()),
            None,
            coverage.undelivered_watermark(&inbox()),
            &mut WalkProgress::default(),
        )
        .await;
        let ledger = publisher.writer.get_ledger().await.expect("read ledger");
        drop(publisher);
        task.await.expect("writer drained");
        (result, receiver, ledger)
    }

    #[tokio::test]
    async fn folder_page_rejects_foreign_clean_removals() {
        let archive = CursorScope::Folder(bifrost_types::FolderId("archive".into()));
        let page = folder_page(bifrost_types::InventoryCoverageReport::complete(
            bifrost_types::CoverageDomain::full(archive),
        ));
        let (result, mut receiver, _) = run_folder_page(page, &LiveSupersedes::new()).await;
        let Err(Error::Account(error)) = result else {
            panic!("{result:?}")
        };
        assert_eq!(
            error.scope(),
            Some(&bifrost_types::ErrorScope::Cursor(inbox()))
        );
        assert!(matches!(
            receiver.try_recv().unwrap().event.as_ref(),
            bifrost_types::SyncEvent::Terminated(_)
        ));
    }

    #[tokio::test]
    async fn folder_page_keeps_suppressions_until_delivery() {
        let live = LiveSupersedes::new();
        live.add(ObjectId("stale".into()));
        let page = folder_page(bifrost_types::InventoryCoverageReport::complete(
            bifrost_types::CoverageDomain::full(inbox()),
        ));
        let (result, mut receiver, _) = run_folder_page(page, &live).await;
        let outcome = result.expect("completed");
        assert_eq!((outcome.seen, outcome.kept), (3, 1));
        let event = receiver.try_recv().expect("held page");
        let bifrost_types::SyncEvent::Batch(batch) = event.event.as_ref() else {
            panic!("expected data")
        };
        assert!(
            matches!(batch.items.as_slice(), [bifrost_types::Change::Inventory(item)] if item.id.0 == "current")
        );
    }

    #[tokio::test]
    async fn folder_page_refuses_wrong_generation_before_barrier_judgment() {
        use bifrost_types::{
            CoverageDomain, InventoryCoverageReport, InventoryObligation, ObligationKey,
            RegionRecovery,
        };
        let mut page = folder_page(InventoryCoverageReport::degraded(
            CoverageDomain::full(inbox()),
            vec![InventoryObligation::Region {
                key: ObligationKey(b"blocked".to_vec()),
                failure_label: "blocked".into(),
                error: crate::test_common::close_refused(),
                recovery: RegionRecovery::barrier(),
            }],
        ));
        page.identity = Some(bifrost_types::IdentityGeneration(vec![2]));
        let (result, _, ledger) = run_folder_page(page, &LiveSupersedes::new()).await;
        assert!(matches!(result, Err(Error::Superseded)), "{result:?}");
        assert!(ledger.completion_permitted(&inbox()));
    }

    #[test]
    fn an_unpopulated_set_forwards_every_inventory_entry() {
        // The production state: nothing calls `add`, so backfill keeps
        // every entry. Pinned deliberately - a change that starts
        // populating the set flips this test, which is the moment to
        // re-read the `LiveSupersedes` docs on why "we broadcast it" is
        // not evidence the consumer received it.
        let live = LiveSupersedes::new();
        let mut kept = vec![entry("a"), entry("b"), entry("c")];
        let mut removed = Vec::new();
        filter_inventory_supersedes(&mut kept, &mut removed, &live);
        assert_eq!(kept.len(), 3);
        assert!(removed.is_empty());
        assert!(live.is_empty());
    }

    #[test]
    fn live_supersedes_filters_inventory_removals_and_same_page_entries() {
        let live = LiveSupersedes::new();
        let id = ObjectId("readded".into());
        live.add(id.clone());
        let removed_only_id = ObjectId("readded-through-removal".into());
        live.add(removed_only_id.clone());

        let mut kept = vec![entry("readded"), entry("still-present")];
        let mut kept_removed = vec![id, removed_only_id, ObjectId("still-removed".into())];
        filter_inventory_supersedes(&mut kept, &mut kept_removed, &live);

        assert_eq!(
            kept.iter()
                .map(|item| item.id.0.as_str())
                .collect::<Vec<_>>(),
            vec!["still-present"]
        );
        assert_eq!(
            kept_removed
                .iter()
                .map(|id| id.0.as_str())
                .collect::<Vec<_>>(),
            vec!["still-removed"]
        );
        assert!(live.is_empty());
    }

    #[test]
    fn supersedes_records_and_consumes() {
        let live = LiveSupersedes::new();
        let id = ObjectId("abc".into());
        live.add(id.clone());
        assert_eq!(live.len(), 1);
        assert!(live.take(&id));
        assert!(live.is_empty());
        assert!(!live.take(&id));
    }

    #[test]
    fn take_leaves_the_ring_slot_alone() {
        // `take` is O(1) because it never touches `order`. The
        // observable footprint of that is the ring keeping its slot
        // count across a hit; a scan-out would drop it to 1.
        let live = LiveSupersedes::with_capacity(8);
        live.add(ObjectId("a".into()));
        live.add(ObjectId("b".into()));
        assert_eq!(live.ring_len(), 2);
        assert!(live.take(&ObjectId("a".into())));
        assert_eq!(live.ring_len(), 2, "the tombstone stays in the ring");
        assert_eq!(live.len(), 1, "but it no longer suppresses anything");
    }

    #[test]
    fn a_tombstone_never_causes_a_suppression() {
        // The one outcome worse than a duplicate emit would be
        // suppressing an object that should have been forwarded.
        // Suppression reads `present` only, so a slot lingering in
        // `order` can never grant one - not before eviction, not after,
        // and not while other ids churn past it.
        let live = LiveSupersedes::with_capacity(4);
        let ghost = ObjectId("ghost".into());
        live.add(ghost.clone());
        assert!(live.take(&ghost));
        for id in ["p", "q", "r", "s", "t", "u"] {
            live.add(ObjectId(id.into()));
            assert!(
                !live.take(&ghost),
                "a tombstoned id must stay unsuppressed however the ring churns"
            );
        }
    }

    #[test]
    fn tombstones_do_not_break_the_capacity_bound() {
        // Ring slots are still bounded by `cap` even though `take`
        // leaves them behind, so a take-heavy cold start cannot grow
        // the set without limit.
        let live = LiveSupersedes::with_capacity(4);
        for n in 0..64 {
            live.add(ObjectId(format!("id-{n}")));
            if n % 3 == 0 {
                let _ = live.take(&ObjectId(format!("id-{n}")));
            }
            assert!(live.ring_len() <= 4);
            assert!(live.len() <= live.ring_len());
        }
    }

    #[test]
    fn evicting_a_tombstone_lets_membership_grow_back_to_capacity() {
        // Popping a tombstone removes nothing from `present`, so the
        // live set reconverges on `cap` instead of being permanently
        // eroded by earlier takes. This is why eviction needs no
        // skip-stale loop: the plain single-pop self-heals.
        let live = LiveSupersedes::with_capacity(3);
        live.add(ObjectId("a".into()));
        live.add(ObjectId("b".into()));
        live.add(ObjectId("c".into()));
        assert!(live.take(&ObjectId("a".into())));
        assert_eq!(live.len(), 2);
        assert_eq!(live.ring_len(), 3, "a's slot is a tombstone");

        // "a"'s tombstone is at the front, so this add reclaims it and
        // spares a live entry.
        live.add(ObjectId("d".into()));
        assert_eq!(live.len(), 3);
        assert!(live.take(&ObjectId("b".into())));
        assert!(live.take(&ObjectId("c".into())));
        assert!(live.take(&ObjectId("d".into())));
    }

    #[test]
    fn re_adding_a_taken_id_costs_at_most_a_duplicate() {
        // The single behavioral consequence of tombstoning: a taken id
        // that the live stream announces again owns two ring slots, so
        // evicting the older one drops the live entry early. That costs
        // a suppression (a duplicate emit), never a wrong suppression.
        let live = LiveSupersedes::with_capacity(2);
        let x = ObjectId("x".into());
        live.add(x.clone());
        assert!(live.take(&x));
        live.add(x.clone());
        assert!(live.len() <= 2);
        // Whatever eviction does to x's two slots, the invariant that
        // matters holds: x is suppressed at most once more.
        live.add(ObjectId("y".into()));
        live.add(ObjectId("z".into()));
        // Whichever way eviction resolved x's two slots, x is
        // suppressible at most once more - never twice off one `add`,
        // and never after it has been consumed.
        let _ = live.take(&x);
        assert!(!live.take(&x), "never suppressible twice from one add");
    }

    #[test]
    fn supersedes_caps_at_capacity() {
        let live = LiveSupersedes::with_capacity(3);
        live.add(ObjectId("a".into()));
        live.add(ObjectId("b".into()));
        live.add(ObjectId("c".into()));
        live.add(ObjectId("d".into()));
        assert_eq!(live.len(), 3);
        // "a" was evicted; "b","c","d" remain.
        assert!(!live.take(&ObjectId("a".into())));
        assert!(live.take(&ObjectId("b".into())));
        assert!(live.take(&ObjectId("c".into())));
        assert!(live.take(&ObjectId("d".into())));
    }
}
