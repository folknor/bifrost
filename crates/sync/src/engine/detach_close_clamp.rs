//! `detach`'s teardown phases each get their OWN `detach_timeout` budget.
//!
//! Detach waits for workers, drains the writer, takes the reopen lock
//! and calls `Account::close()`. Sharing a deadline across them silently
//! zeroes whichever phase runs last, which is a
//! bug twice over - once for the close, which a straggler worker could report as
//! hung on a path where nothing was wrong, and once for the writer, which a
//! straggler worker could get aborted with unpersisted acknowledged work, the
//! exact outcome the two-phase ordering and `take_ack_writer` exist to prevent.
//!
//! The scoped membership refresh and deferred inventory walk both exit
//! on shutdown even if their provider streams stall.
//!
//! Every test runs current-thread under `start_paused`, so the elapsed readings
//! below are virtual and exact rather than wall-clock guesses; there are no real
//! sleeps here.

use std::sync::Arc;
use std::time::Duration;

use crate::engine::context::{WorkerRole, WorkerTask};
use crate::test_common as common;
use crate::{CheckpointStore, EngineConfig, InMemoryCheckpointStore, SyncEngine};
use bifrost_types::{
    AccountFactory, AccountId, CursorScope, FolderId, MembershipScope, ScopeLifecycle,
    ScopeLifecycleEvent,
};

async fn attach(account_id: &AccountId, stub: Arc<common::StubAccount>) -> SyncEngine {
    let engine = SyncEngine::builder(Arc::new(InMemoryCheckpointStore::default()))
        .config(EngineConfig::default())
        .build()
        .expect("engine config is valid");
    let factory: Arc<dyn AccountFactory> = Arc::new(common::StubFactory::queue(vec![stub]));
    engine
        .attach(account_id.clone(), factory)
        .await
        .expect("attach succeeds");
    engine
}

/// A `close()` that never answers costs `detach` its timeout, and no more.
///
/// The gate is never notified, so the provider's close is hung for good. Without
/// the clamp `detach` never returns and the outer timeout below is what fires -
/// which is the ablation: remove the `tokio::time::timeout` around `close()` in
/// `close_within` and this test fails on "the detach is clamped, not hung".
///
/// The elapsed assertion is what separates this from the refusal case in the
/// next test: a clamped hang spends the whole budget, a refusal spends none of
/// it. Both end with the same warn-and-drop treatment, so the outcome alone
/// cannot tell them apart.
#[tokio::test(start_paused = true)]
async fn a_close_that_never_returns_does_not_hang_detach() {
    let account_id = AccountId("detach-close-hangs".to_owned());
    let mut stub = common::StubAccount::new(vec![CursorScope::Account]);
    stub.close_gate = Some(Arc::new(tokio::sync::Notify::new()));
    let stub = Arc::new(stub);
    let closed = Arc::clone(&stub.closed);
    let engine = attach(&account_id, Arc::clone(&stub)).await;

    let started = tokio::time::Instant::now();
    tokio::time::timeout(
        EngineConfig::default().detach_timeout * 10,
        engine.detach(&account_id),
    )
    .await
    .expect("the detach is clamped, not hung")
    .expect("a close that hangs is not reported to the caller, exactly as a close that fails");
    let elapsed = started.elapsed();

    assert_eq!(
        closed.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the close was reached; it simply never answered"
    );
    assert_eq!(
        stub.close_returned
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "and it never answered: the future was dropped at the deadline"
    );
    assert!(
        elapsed >= EngineConfig::default().detach_timeout,
        "a hung close must be given its whole budget before the handle is abandoned; \
         waited {elapsed:?}"
    );
    // The handle is dropped rather than retained, and nothing can reach it: the
    // slot left `engine.accounts` at the top of the teardown.
    assert!(
        engine.account_changes_stream(&account_id).is_err(),
        "the account is detached whatever its close did"
    );
}

/// A `close()` that REFUSES is absorbed with no wait at all.
///
/// The counterpart reading. The two take different paths to the same outcome -
/// warn, drop the handle, report success to the caller - and this is what pins
/// that the clamp did not turn every close into a timeout: a provider that
/// answers promptly, even with an error, spends none of the budget.
#[tokio::test(start_paused = true)]
async fn a_close_that_fails_is_absorbed_without_spending_the_budget() {
    let account_id = AccountId("detach-close-fails".to_owned());
    let mut stub = common::StubAccount::new(vec![CursorScope::Account]);
    stub.close_fails = true;
    let stub = Arc::new(stub);
    let closed = Arc::clone(&stub.closed);
    let engine = attach(&account_id, Arc::clone(&stub)).await;

    let started = tokio::time::Instant::now();
    engine
        .detach(&account_id)
        .await
        .expect("a failed close is logged, not returned");
    let elapsed = started.elapsed();

    assert_eq!(closed.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        stub.close_returned
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the refusal is an answer: the future ran to completion"
    );
    assert!(
        elapsed < EngineConfig::default().detach_timeout,
        "a close that answers immediately must not be made to wait; waited {elapsed:?}"
    );
    assert!(engine.account_changes_stream(&account_id).is_err());
}

fn folder() -> CursorScope {
    CursorScope::Folder(FolderId("inbox".into()))
}

/// A synthetic worker deliberately ignores shutdown. This keeps the deadline
/// tests independent of which provider calls the real workers can cancel.
async fn park_worker(
    engine: &SyncEngine,
    id: &AccountId,
) -> tokio::sync::oneshot::Receiver<tokio::time::Instant> {
    let (probe, parked, destroyed) = common::StallProbe::install();
    let mut stream = common::stalled(
        Vec::<()>::new(),
        Arc::new(tokio::sync::Notify::new()),
        Some(&probe),
    );
    let join = tokio::spawn(async move {
        futures::StreamExt::next(&mut stream).await;
    });
    engine
        .accounts
        .get(id)
        .expect("slot")
        .workers
        .lock()
        .expect("workers")
        .push(WorkerTask {
            role: WorkerRole::Multiplexer,
            abort: join.abort_handle(),
            join,
        });
    parked.await.expect("synthetic worker parked");
    destroyed
}

#[tokio::test(start_paused = true)]
async fn scoped_membership_refresh_releases_the_listener_on_timeout_and_shutdown() {
    let id = AccountId("scoped-refresh".into());
    let mut stub = common::StubAccount::new(vec![folder()]);
    let (events, rx) = tokio::sync::mpsc::channel(1);
    stub.lifecycle_rx = std::sync::Mutex::new(Some(rx));
    let membership = MembershipScope::Folder(FolderId("first".into()));
    stub.memberships = vec![membership.clone()];
    let stub = Arc::new(stub);
    // Longer than the worker budget so a timeout cannot pass for shutdown.
    let budget = Duration::from_secs(12);
    let engine = SyncEngine::builder(Arc::new(InMemoryCheckpointStore::default()))
        .config(EngineConfig {
            reopen_step_timeout: budget,
            ..EngineConfig::default()
        })
        .build()
        .expect("engine");
    engine
        .attach(
            id.clone(),
            Arc::new(common::StubFactory::queue(vec![Arc::clone(&stub)])),
        )
        .await
        .expect("attach");
    let cursors = Arc::clone(&engine.accounts.get(&id).expect("slot").cursors);
    let stall_next = || {
        let (probe, parked, destroyed) = common::StallProbe::install();
        *stub.memberships_stall.lock().expect("stall lock") =
            Some((Arc::new(tokio::sync::Notify::new()), Some(probe)));
        (parked, destroyed)
    };
    let create = |name: &str| {
        ScopeLifecycleEvent::Lifecycle(ScopeLifecycle::Created(MembershipScope::Folder(FolderId(
            name.into(),
        ))))
    };
    let (first, dropped) = stall_next();
    events.send(create("first")).await.expect("first creation");
    tokio::time::timeout(budget, first)
        .await
        .expect("first refresh starts")
        .expect("parked");
    let started = tokio::time::Instant::now();
    let destroyed = tokio::time::timeout(budget * 2, dropped)
        .await
        .expect("the stalled listing must end while attached")
        .expect("stream dropped");
    assert_eq!(destroyed.duration_since(started), budget);
    // Check before another listing could rebuild the first folder's edge.
    let scope = CursorScope::Folder(FolderId("first".into()));
    assert!(cursors.snapshot(&scope).is_some());
    assert_eq!(cursors.scopes_for_membership(&membership), [scope]);

    let (second, cancelled) = stall_next();
    events
        .send(create("second"))
        .await
        .expect("second creation");
    tokio::time::timeout(budget, second)
        .await
        .expect("next creation proceeds")
        .expect("parked");
    assert!(
        cursors
            .snapshot(&CursorScope::Folder(FolderId("second".into())))
            .is_some()
    );

    let started = tokio::time::Instant::now();
    engine.detach(&id).await.expect("detach");
    let destroyed = cancelled.await.expect("second stream dropped");
    assert!(
        destroyed.duration_since(started) < EngineConfig::default().detach_timeout,
        "shutdown must drop the listing before the worker deadline"
    );
}

/// The close still gets a full budget after the worker deadline expires.
/// Only the deadline abort can drop the parked stream.
/// Ablation: switch the clamp to `timeout_at(deadline, ...)` on the shared
/// worker deadline and the close is cut off before it answers - `closed` still
/// reads 1, since that counter is bumped on entry, and `close_returned`, which
/// is bumped only past the gate, stays at 0.
#[tokio::test(start_paused = true)]
async fn a_slow_close_after_a_straggler_worker_still_completes() {
    let account_id = AccountId("detach-close-after-straggler".to_owned());
    let mut stub = common::StubAccount::new(vec![folder()]);
    let gate = Arc::new(tokio::sync::Notify::new());
    stub.close_gate = Some(Arc::clone(&gate));
    let stub = Arc::new(stub);
    let closed = Arc::clone(&stub.closed);
    let engine = attach(&account_id, Arc::clone(&stub)).await;
    let destroyed = park_worker(&engine, &account_id).await;

    // Release the close a beat after it is entered, so it is genuinely slow and
    // genuinely finite. `notify_waiters` only reaches a waiter already parked,
    // which the poll below establishes.
    let releasing = tokio::spawn({
        let closed = Arc::clone(&closed);
        async move {
            while closed.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            gate.notify_waiters();
        }
    });

    let started = tokio::time::Instant::now();
    tokio::time::timeout(
        EngineConfig::default().detach_timeout * 10,
        engine.detach(&account_id),
    )
    .await
    .expect("the detach ends")
    .expect("detach succeeds");
    releasing.await.expect("the releaser does not panic");
    let dropped = destroyed.await.expect("worker stream dropped");
    assert!(
        dropped.duration_since(started) >= EngineConfig::default().detach_timeout,
        "straggler must spend the worker budget before close"
    );

    assert_eq!(
        closed.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the close is reached even though a worker had to be aborted at the deadline"
    );
    assert_eq!(
        stub.close_returned
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "and it RAN TO COMPLETION: the straggler worker spent the worker deadline, \
         not the close's budget"
    );
}

/// The bytes that mark the one consumer acknowledgement [`StallingAckStore`]
/// parks on. Everything else the engine writes - establishment cursors, ledger
/// updates - goes straight through, so the stall is aimed at the writer's final
/// drain and nothing else.
const ACKED_STATE: &[u8] = b"consumer-acked";

/// An `InMemoryCheckpointStore` whose `apply_transition` PARKS on one specific
/// consumer acknowledgement until released.
///
/// This is how "the ack writer still has outstanding acknowledged work when the
/// worker phase ends" is staged. The writer picks the ack up, enters the store,
/// and is still inside it when `detach` reaches its writer phase.
struct StallingAckStore {
    inner: Arc<InMemoryCheckpointStore>,
    detached_result:
        std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Result<(), crate::Error>>>>,
    gate: Arc<tokio::sync::Notify>,
    /// Bumped when the gated write is ENTERED, before the park, so the test can
    /// wait for the writer to really be inside the store.
    entered: Arc<std::sync::atomic::AtomicUsize>,
    /// Bumped when the gated write is about to delegate to the inner store. A
    /// writer aborted mid-park leaves this behind `entered`.
    released: Arc<std::sync::atomic::AtomicUsize>,
}

impl StallingAckStore {
    fn new(gate: Arc<tokio::sync::Notify>) -> Self {
        Self {
            inner: Arc::new(InMemoryCheckpointStore::default()),
            detached_result: std::sync::Mutex::new(None),
            gate,
            entered: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            released: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    fn is_gated(transition: &crate::CheckpointTransition) -> bool {
        matches!(
            &transition.checkpoint,
            bifrost_types::Checkpoint::Change(cursor)
                if cursor.server_state.bytes == ACKED_STATE
        )
    }
}

impl CheckpointStore for StallingAckStore {
    crate::delegate_store_bookkeeping!(inner);

    fn clear_account_checkpoints<'a>(
        &'a self,
        account: &'a bifrost_types::AccountId,
        fence: crate::cursor::AttachmentFence,
        ledger: crate::cursor::DebtLedger,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), crate::Error>> + Send + 'a>>
    {
        self.inner.clear_account_checkpoints(account, fence, ledger)
    }

    fn apply_transition<'a>(
        &'a self,
        account: &'a AccountId,
        fence: crate::cursor::AttachmentFence,
        transition: crate::CheckpointTransition,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), crate::Error>> + Send + 'a>>
    {
        if !Self::is_gated(&transition) {
            return self.inner.apply_transition(account, fence, transition);
        }
        let detached_result = self.detached_result.lock().expect("result lock").take();
        if let Some(done) = detached_result {
            let inner = Arc::clone(&self.inner);
            let gate = Arc::clone(&self.gate);
            let account = account.clone();
            let entered = Arc::clone(&self.entered);
            // Model a backend queue whose work survives the caller's future.
            let work = tokio::spawn(async move {
                entered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                gate.notified().await;
                let result = inner.apply_transition(&account, fence, transition).await;
                let _ = done.send(result);
            });
            return Box::pin(async move {
                work.await.expect("backend work");
                unreachable!("the old writer was detached before release")
            });
        }
        let gate = Arc::clone(&self.gate);
        let entered = Arc::clone(&self.entered);
        let released = Arc::clone(&self.released);
        Box::pin(async move {
            // The park future is created BEFORE the counter is published, so a
            // releaser reacting to the counter cannot notify into the gap
            // between the two and be missed by `notify_waiters`.
            let parked = gate.notified();
            entered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            parked.await;
            released.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner
                .apply_transition(account, fence, transition)
                .await
        })
    }

    fn get_change_cursor<'a>(
        &'a self,
        account: &'a AccountId,
        scope: &'a CursorScope,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<Option<bifrost_types::ChangeCursor>, crate::Error>,
                > + Send
                + 'a,
        >,
    > {
        self.inner.get_change_cursor(account, scope)
    }

    fn read_backfill_lane<'a>(
        &'a self,
        account: &'a AccountId,
        scope: &'a CursorScope,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        crate::LaneRead<bifrost_types::BackfillCheckpoint>,
                        crate::Error,
                    >,
                > + Send
                + 'a,
        >,
    > {
        self.inner.read_backfill_lane(account, scope)
    }

    fn put_ledger<'a>(
        &'a self,
        account: &'a AccountId,
        fence: crate::cursor::AttachmentFence,
        ledger: crate::DebtLedger,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), crate::Error>> + Send + 'a>>
    {
        self.inner.put_ledger(account, fence, ledger)
    }

    fn get_ledger<'a>(
        &'a self,
        account: &'a AccountId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<crate::DebtLedger, crate::Error>> + Send + 'a>,
    > {
        self.inner.get_ledger(account)
    }

    fn retire_lane<'a>(
        &'a self,
        account: &'a AccountId,
        fence: crate::cursor::AttachmentFence,
        scope: &'a CursorScope,
        lane: crate::PurgeLane,
        expect: crate::RetireExpect,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, crate::Error>> + Send + 'a>>
    {
        self.inner.retire_lane(account, fence, scope, lane, expect)
    }
}

/// A straggler worker must not cost the ack writer its final drain.
///
/// Park a stream worker and release the store just after the worker
/// deadline. Sharing that deadline with the writer would abort the write.
/// The release timer alone would account for the elapsed time, so measure
/// the lifetime of the parked stream separately, inside its Drop.
#[tokio::test(start_paused = true)]
async fn a_straggler_worker_does_not_cost_the_ack_writer_its_drain() {
    let account_id = AccountId("detach-writer-drain".to_owned());
    let mut stub = common::StubAccount::new(vec![folder()]);
    stub.changes_hook = Some(Arc::new(|cursor| {
        if cursor.scope == folder() {
            vec![bifrost_types::SyncEvent::Done(Some(
                bifrost_types::Checkpoint::Change(common::cursor_for(&cursor.scope, ACKED_STATE)),
            ))]
        } else {
            Vec::new()
        }
    }));
    stub.changes_stall = Some(Arc::new(tokio::sync::Notify::new()));
    let stub = Arc::new(stub);

    let store_gate = Arc::new(tokio::sync::Notify::new());
    let store = Arc::new(StallingAckStore::new(Arc::clone(&store_gate)));
    let entered = Arc::clone(&store.entered);
    let released = Arc::clone(&store.released);
    let engine = SyncEngine::builder(Arc::clone(&store) as Arc<dyn CheckpointStore>)
        .config(EngineConfig::default())
        .build()
        .expect("engine config is valid");
    let factory: Arc<dyn AccountFactory> =
        Arc::new(common::StubFactory::queue(vec![Arc::clone(&stub)]));
    engine
        .attach(account_id.clone(), factory)
        .await
        .expect("attach succeeds");
    let engine = Arc::new(engine);

    let mut subscriber = engine
        .account_changes_stream(&account_id)
        .expect("attached account has a change stream");
    let destroyed = park_worker(&engine, &account_id).await;

    // A real delivered publication supplies the acknowledgement token.
    let token = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let event = subscriber.recv().await.expect("published event");
            if matches!(event.checkpoint.as_ref(), Some(bifrost_types::Checkpoint::Change(cursor))
                if cursor.server_state.bytes == ACKED_STATE)
            {
                break event.ack_token().expect("checkpoint token").clone();
            }
        }
    })
    .await
    .expect("acknowledgeable change arrives");
    // Acknowledged work, outstanding: the writer takes it and parks in the store.
    let acking = tokio::spawn({
        let engine = Arc::clone(&engine);
        let account_id = account_id.clone();
        async move { engine.ack(&account_id, token).await }
    });
    tokio::time::timeout(Duration::from_secs(120), async {
        while entered.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the ack writer reaches the checkpoint store");
    assert!(
        !acking.is_finished(),
        "the staging requires the acknowledgement to still be in flight when the \
         detach begins; a finished one persists nothing to observe"
    );

    // Released a beat AFTER the worker deadline, so the drain can only finish on
    // a budget the worker phase did not already spend.
    let releasing = tokio::spawn(async move {
        tokio::time::sleep(EngineConfig::default().detach_timeout + Duration::from_millis(100))
            .await;
        store_gate.notify_waiters();
    });

    let started = tokio::time::Instant::now();
    tokio::time::timeout(
        EngineConfig::default().detach_timeout * 10,
        engine.detach(&account_id),
    )
    .await
    .expect("the detach ends")
    .expect("detach succeeds");
    let elapsed = started.elapsed();
    releasing.await.expect("the releaser does not panic");

    // The staging's own premise, pinned directly rather than through elapsed
    // time. The stalled provider stream can only be destroyed by the worker
    // deadline's abort (its gate is never released), and the instant comes from
    // inside `Drop`, so this says the straggler really did hold the worker phase
    // for its whole budget. Elapsed time cannot say that here: the store's
    // release timer alone would carry it past `detach_timeout`.
    let destroyed_at = tokio::time::timeout(Duration::from_secs(1), destroyed)
        .await
        .expect("the stalled worker stream is destroyed")
        .expect("the drop stamp is delivered");
    assert!(
        destroyed_at.duration_since(started) >= EngineConfig::default().detach_timeout,
        "the staging requires a worker that really is a straggler: the parked \
         worker stream must survive until the worker deadline aborts it, so the \
         writer phase begins with none of that deadline left. it was destroyed \
         {:?} after detach began",
        destroyed_at.duration_since(started)
    );
    assert!(
        elapsed < EngineConfig::default().detach_timeout * 2,
        "and the writer phase must not have burnt its own whole budget either - \
         the store answered a beat after the worker deadline. waited {elapsed:?}"
    );
    assert_eq!(
        released.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the writer was still alive to finish the store write: the straggler spent \
         the worker deadline, not the writer's drain budget"
    );
    assert_eq!(
        acking
            .await
            .expect("the acknowledging task does not panic")
            .expect("the acknowledgement was persisted, not abandoned with the writer"),
        crate::AckOutcome::Durable,
    );

    let persisted = store
        .get_change_cursor(&account_id, &folder())
        .await
        .expect("the store answers")
        .expect("the acknowledged cursor is durable");
    assert_eq!(
        persisted.server_state.bytes, ACKED_STATE,
        "the durable row is the consumer's acknowledgement, not the establishment cursor"
    );
}

/// A deferred inventory walk parked on its provider stream leaves at detach,
/// not at the worker deadline.
///
/// The fusion walk polls the provider stream under the slot's shutdown token,
/// so the cancel `detach` issues drops the stream at once. Before that arm
/// existed this worker was the canonical straggler: a stream that neither
/// yields nor ends held `detach` for its whole `detach_timeout` and was then
/// aborted.
///
/// Measured from inside the stream's `Drop`, as the straggler test above does
/// and for the same reason: total elapsed would say nothing about which worker
/// held the phase. Ablation: poll the stream without the shutdown arm in
/// `InventoryFusion::run_stream` and the stream survives until the worker
/// deadline aborts it, failing the destruction-time assertion.
#[tokio::test(start_paused = true)]
async fn a_parked_inventory_walk_is_dropped_at_detach_not_at_the_deadline() {
    let account_id = AccountId("detach-inventory-walk-leaves".to_owned());
    let mut stub = common::StubAccount::new(vec![
        CursorScope::Account,
        CursorScope::Type(bifrost_types::ObjectType::Contact),
    ]);
    stub.establishment = |scope| match scope {
        CursorScope::Type(_) => bifrost_types::CursorEstablishment::EstablishViaInventory,
        other => {
            bifrost_types::CursorEstablishment::Ready(common::cursor_for(other, b"stub-ready"))
        }
    };
    // Never notified: only the shutdown arm can end this walk early.
    stub.inventory_stall = Some(Arc::new(tokio::sync::Notify::new()));
    let (probe, parked, destroyed) = common::StallProbe::install();
    *stub
        .inventory_stall_probe
        .lock()
        .expect("inventory stall probe lock") = Some(probe);
    let stub = Arc::new(stub);
    let engine = attach(&account_id, Arc::clone(&stub)).await;
    let _subscriber = engine
        .account_changes_stream(&account_id)
        .expect("attached account has a change stream");
    tokio::time::timeout(Duration::from_secs(120), parked)
        .await
        .expect("the deferred inventory worker parks in its walk")
        .expect("the parked signal is not dropped");

    let started = tokio::time::Instant::now();
    engine.detach(&account_id).await.expect("detach succeeds");
    let destroyed_at = tokio::time::timeout(Duration::from_secs(1), destroyed)
        .await
        .expect("the parked inventory stream is destroyed")
        .expect("the drop stamp is delivered");
    assert!(
        destroyed_at.duration_since(started) < EngineConfig::default().detach_timeout,
        "the walk must leave on the slot's cancel, not be aborted at the worker \
         deadline: the stream was destroyed {:?} after detach began",
        destroyed_at.duration_since(started)
    );
}

#[tokio::test(start_paused = true)]
async fn detached_backend_work_cannot_overwrite_a_successor_checkpoint() {
    use bifrost_types::{Checkpoint, SyncEvent};
    use std::sync::atomic::Ordering;

    let account_id = AccountId("detach-backend-work".into());
    let scope = CursorScope::Account;
    let mut initial = common::StubAccount::new(vec![scope.clone()]);
    initial.changes_hook = Some(Arc::new(|cursor| {
        vec![SyncEvent::Done(Some(Checkpoint::Change(
            common::cursor_for(&cursor.scope, ACKED_STATE),
        )))]
    }));
    initial.changes_stall = Some(Arc::new(tokio::sync::Notify::new()));
    let gate = Arc::new(tokio::sync::Notify::new());
    let store = Arc::new(StallingAckStore::new(Arc::clone(&gate)));
    let (done, finished) = tokio::sync::oneshot::channel();
    *store.detached_result.lock().expect("result lock") = Some(done);
    let engine = Arc::new(
        SyncEngine::builder(Arc::clone(&store) as Arc<dyn CheckpointStore>)
            .build()
            .expect("engine"),
    );
    engine
        .attach(
            account_id.clone(),
            Arc::new(common::StubFactory::queue(vec![Arc::new(initial)])),
        )
        .await
        .expect("initial attach");
    let mut subscriber = engine.account_changes_stream(&account_id).expect("changes");
    let token = loop {
        let event = subscriber.recv().await.expect("published event");
        if matches!(&event.checkpoint, Some(Checkpoint::Change(cursor)) if cursor.server_state.bytes == ACKED_STATE)
        {
            break event.ack_token().expect("token").clone();
        }
    };
    let ack = tokio::spawn({
        let engine = Arc::clone(&engine);
        let account_id = account_id.clone();
        async move { engine.ack(&account_id, token).await }
    });
    while store.entered.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    engine.detach(&account_id).await.expect("detach");
    assert!(
        ack.await.expect("ack task").is_err(),
        "the ack did not drain"
    );

    let successor = SyncEngine::builder(Arc::clone(&store) as Arc<dyn CheckpointStore>)
        .build()
        .expect("successor engine");
    let replacement = Arc::new(common::StubAccount::new(vec![scope.clone()]));
    successor
        .attach(
            account_id.clone(),
            Arc::new(common::StubFactory::queue(vec![replacement])),
        )
        .await
        .expect("successor attach");
    let durable = store
        .get_change_cursor(&account_id, &scope)
        .await
        .expect("read");
    assert!(
        durable
            .as_ref()
            .is_some_and(|row| row.server_state.bytes != ACKED_STATE)
    );

    gate.notify_one();
    assert!(matches!(finished.await.expect("backend completed"),
        Err(crate::Error::AttachmentFenced(id)) if id == account_id));
    assert_eq!(
        store
            .get_change_cursor(&account_id, &scope)
            .await
            .expect("read"),
        durable
    );
    successor
        .detach(&account_id)
        .await
        .expect("successor detach");
}
