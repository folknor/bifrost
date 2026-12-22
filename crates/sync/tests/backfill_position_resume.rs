//! One partition of many pages, the shape JMAP and Gmail backfill, interrupted
//! and continued from the position its last acknowledged page carries.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bifrost_sync::{CheckpointStore, InMemoryCheckpointStore, SyncEngine, backfill::BackfillState};
use bifrost_types::{
    AccountId, Change, Checkpoint, CoverageDomain, CursorScope, InventoryBatch,
    InventoryCompletion, InventoryCoverageReport, InventoryEvent, OpaqueProgressBytes,
    PageBoundary, PartitionEnd, Rebaseline, SyncEvent,
};

const PAGES: usize = 6;
const SCOPE: CursorScope = CursorScope::Account;

/// Page `n` and the position after it.
fn page(n: usize) -> [InventoryEvent; 2] {
    [
        InventoryEvent::Batch(
            InventoryBatch::try_new(
                vec![bifrost_types::InventoryEntry {
                    id: bifrost_types::ObjectId(format!("m{n}")),
                    memberships: Vec::new(),
                    blob_id: None,
                    fingerprint: bifrost_types::Fingerprint {
                        server_version: bifrost_types::ServerVersion::Unavailable,
                        size: None,
                        flags_hash: 0,
                    },
                    thread_id: None,
                    message_id: None,
                    references: Vec::new(),
                    in_reply_to: None,
                }],
                PageBoundary::Page,
                Duration::ZERO,
                0,
                None,
                InventoryCoverageReport::complete(CoverageDomain::full(SCOPE)),
            )
            .expect("a page boundary"),
        ),
        InventoryEvent::Position(OpaqueProgressBytes(n.to_string().into_bytes())),
    ]
}

fn done() -> InventoryEvent {
    InventoryEvent::Done(InventoryCompletion::complete(
        CoverageDomain::full(SCOPE),
        None,
        PartitionEnd::Exhausted,
    ))
}

fn dropped_connection() -> InventoryEvent {
    InventoryEvent::Terminated(
        bifrost_types::AccountErrorBuilder::new(bifrost_types::PrimaryCause::Transport(
            bifrost_types::TransportCause::new(bifrost_types::TransportErrorKind::Network, None),
        ))
        .try_build()
        .expect("valid classification"),
    )
}

/// Pages `from..PAGES`, failing before page `fails_at` if it is among them.
fn walk(from: usize, fails_at: Option<usize>) -> Vec<InventoryEvent> {
    let end = fails_at.filter(|at| *at >= from).unwrap_or(PAGES);
    let mut events: Vec<_> = (from..end).flat_map(page).collect();
    events.push(if end < PAGES {
        dropped_connection()
    } else {
        done()
    });
    events
}

/// An account whose first walk fails before page `fails_at` and whose continued
/// walks succeed.
fn account(fails_at: Option<usize>) -> common::StubAccount {
    let mut account = common::StubAccount::new(vec![SCOPE]);
    account.partition_hook = Some(Arc::new(move |_, _| walk(0, fails_at)));
    account.partition_resume_hook = Some(Arc::new(|position| {
        let after: usize = String::from_utf8_lossy(&position.0)
            .parse()
            .expect("position");
        walk(after + 1, None)
    }));
    account
}

async fn attach(
    id: &AccountId,
    store: &Arc<InMemoryCheckpointStore>,
    account: &Arc<common::StubAccount>,
) -> SyncEngine {
    let engine = SyncEngine::builder(Arc::clone(store) as Arc<dyn CheckpointStore>)
        .build()
        .expect("engine");
    engine
        .attach(
            id.clone(),
            Arc::new(common::StubFactory::queue(vec![Arc::clone(account)])),
        )
        .await
        .expect("attach");
    engine
}

/// The ids an event lists, and whether it opens a rebaseline sweep.
fn read(event: &SyncEvent<Change>) -> (Vec<String>, bool) {
    let SyncEvent::Batch(batch) = event else {
        return (Vec::new(), false);
    };
    let mut ids = Vec::new();
    let mut begins = false;
    for item in &batch.items {
        match item {
            Change::Inventory(entry) => ids.push(entry.id.0.clone()),
            Change::Rebaseline(Rebaseline::Begin { .. }) => begins = true,
            _ => {}
        }
    }
    (ids, begins)
}

/// Read and acknowledge until the backfill completes, or `pages` pages were
/// acknowledged. Answers the ids listed, in order, and the receiver: dropped
/// before the detach, it would lose the pages it never read, which discards the
/// scope's rows.
async fn consume(
    engine: &SyncEngine,
    id: &AccountId,
    pages: usize,
) -> (Vec<String>, bifrost_sync::delivery::ChangesReceiver) {
    let mut receiver = engine.account_changes_stream(id).expect("subscribe");
    let mut listed = Vec::new();
    while listed.len() < pages {
        let event = tokio::time::timeout(Duration::from_secs(120), receiver.recv())
            .await
            .expect("the walk goes on")
            .expect("stream open");
        listed.extend(read(&event.event).0);
        let completes = matches!(&event.checkpoint, Some(Checkpoint::Backfill(row))
            if row.partition == bifrost_sync::backfill::partitioner::completion_partition());
        if let Some(token) = event.ack_token().cloned() {
            let outcome = engine.ack(id, token).await.expect("ack");
            assert_eq!(outcome, bifrost_sync::AckOutcome::Durable);
        }
        if completes {
            break;
        }
    }
    (listed, receiver)
}

fn ids(range: std::ops::Range<usize>) -> Vec<String> {
    range.map(|n| format!("m{n}")).collect()
}

fn position(n: usize) -> OpaqueProgressBytes {
    OpaqueProgressBytes(n.to_string().into_bytes())
}

/// Ablation: planning every fixed walk from its beginning lists the first pages
/// again and records no continued walk.
#[tokio::test(start_paused = true)]
async fn a_failed_walk_continues_after_its_last_acknowledged_page() {
    let id = AccountId("position-failure".into());
    let store = Arc::new(InMemoryCheckpointStore::default());
    let account = Arc::new(account(Some(4)));
    let engine = attach(&id, &store, &account).await;
    let (listed, _receiver) = consume(&engine, &id, usize::MAX).await;
    assert_eq!(listed, ids(0..PAGES));
    assert_eq!(*account.resumed_from.lock().unwrap(), [position(3)]);
    assert_eq!(account.walked_partitions().len(), 1);
    let row = store.get_backfill(&id, &SCOPE).await.unwrap().expect("row");
    assert_eq!(
        row.progress.items_done, PAGES as u64,
        "the count covers the whole mailbox, not the continued part"
    );
    engine.detach(&id).await.expect("detach");
}

/// The position outlives the process, and the continued walk earns the
/// completion marker: a third start lists nothing.
#[tokio::test(start_paused = true)]
async fn a_walk_cut_off_by_a_detach_continues_at_the_next_attach() {
    let id = AccountId("position-reattach".into());
    let store = Arc::new(InMemoryCheckpointStore::default());
    let engine = attach(&id, &store, &Arc::new(account(None))).await;
    let (listed, _receiver) = consume(&engine, &id, 2).await;
    assert_eq!(listed, ids(0..2));
    engine.detach(&id).await.expect("detach");

    let second = Arc::new(account(None));
    let engine = attach(&id, &store, &second).await;
    let (listed, _receiver) = consume(&engine, &id, usize::MAX).await;
    assert_eq!(listed, ids(2..PAGES));
    assert_eq!(*second.resumed_from.lock().unwrap(), [position(1)]);
    engine.detach(&id).await.expect("detach");

    let third = Arc::new(account(None));
    let engine = attach(&id, &store, &third).await;
    let mut receiver = engine.account_changes_stream(&id).expect("subscribe");
    while let Ok(event) = tokio::time::timeout(Duration::from_secs(60), receiver.recv()).await {
        assert_eq!(read(&event.expect("open").event).0, Vec::<String>::new());
    }
    assert_eq!(
        engine.backfill_registry().snapshot(&id, &SCOPE),
        Some(BackfillState::Completed)
    );
    assert!(third.walked_partitions().is_empty());
    assert!(third.resumed_from.lock().unwrap().is_empty());
}

/// A position the account no longer knows costs one request: the same attempt
/// lists the partition whole and completes it.
#[tokio::test(start_paused = true)]
async fn a_refused_position_walks_the_partition_whole_in_the_same_attempt() {
    let id = AccountId("position-refused".into());
    let store = Arc::new(InMemoryCheckpointStore::default());
    let engine = attach(&id, &store, &Arc::new(account(None))).await;
    let _held = consume(&engine, &id, 3).await;
    engine.detach(&id).await.expect("detach");

    let mut refusing = account(None);
    refusing.partition_resume_hook = None;
    let refusing = Arc::new(refusing);
    let engine = attach(&id, &store, &refusing).await;
    let (listed, _receiver) = consume(&engine, &id, usize::MAX).await;
    assert_eq!(listed, ids(0..PAGES));
    assert_eq!(refusing.resumed_from.lock().unwrap().len(), 1);
    assert_eq!(refusing.walked_partitions().len(), 1);
    engine.detach(&id).await.expect("detach");
}

fn enable_sweep(account: &mut common::StubAccount) {
    account.rebaseline_hook = Some(Arc::new(|cursor| {
        vec![InventoryEvent::Done(InventoryCompletion::complete(
            CoverageDomain::full(cursor.scope.clone()),
            Some(Checkpoint::Change(common::cursor_for(
                &cursor.scope,
                b"rebased",
            ))),
            PartitionEnd::Exhausted,
        ))]
    }));
}

/// A retry fails before listing anything beyond the acknowledged prefix.
/// The consumer should see the repair even in a session shorter than the
/// ten-minute timeout for a walk still in flight.
#[tokio::test(start_paused = true)]
async fn a_sweep_runs_in_a_short_session_when_backfill_stops_advancing() {
    let id = AccountId("position-stalled".into());
    let store = Arc::new(InMemoryCheckpointStore::default());
    let mut stub = account(Some(2));
    stub.partition_resume_hook = Some(Arc::new(|_| vec![dropped_connection()]));
    enable_sweep(&mut stub);
    let stub = Arc::new(stub);
    let engine = attach(&id, &store, &stub).await;
    let mut receiver = engine.account_changes_stream(&id).expect("subscribe");
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let event = receiver.recv().await.expect("stream open");
            if read(&event.event).1 {
                assert_eq!(*stub.resumed_from.lock().unwrap(), [position(1)]);
            }
            let Some(token) = event.ack_token().cloned() else {
                continue;
            };
            let outcome = engine.ack(&id, token).await.expect("ack");
            if matches!(outcome, bifrost_sync::AckOutcome::RebaselineSettled { .. }) {
                break;
            }
        }
    })
    .await
    .expect("the stalled retry lets the sweep settle");
    assert_eq!(
        engine.backfill_registry().snapshot(&id, &SCOPE),
        Some(BackfillState::Retrying)
    );
    drop(receiver);
    engine.detach(&id).await.expect("detach");
}

/// A first attach always owes the consumer a rebaseline sweep. It does not start
/// while the backfill gets further: it would refuse every page of it. It runs
/// once the backfill is complete.
///
/// Ablation: deferring only sweeps owed for backfill sightings starts this one
/// at once, and the download is refused from its first page.
#[tokio::test(start_paused = true)]
async fn a_sweep_waits_for_a_backfill_that_gets_further() {
    let id = AccountId("position-sweep".into());
    let store = Arc::new(InMemoryCheckpointStore::default());
    // Two failures, so the sweep also has the retry waits to start in.
    let mut account = account(Some(2));
    let resumes = Arc::new(AtomicUsize::new(0));
    account.partition_resume_hook = Some(Arc::new(move |position| {
        let after: usize = String::from_utf8_lossy(&position.0).parse().unwrap();
        let first = resumes.fetch_add(1, Ordering::SeqCst) == 0;
        walk(after + 1, first.then_some(4))
    }));
    enable_sweep(&mut account);
    let account = Arc::new(account);
    let engine = attach(&id, &store, &account).await;
    let mut receiver = engine.account_changes_stream(&id).expect("subscribe");
    let mut listed = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(300), receiver.recv())
            .await
            .expect("the sweep follows the backfill")
            .expect("stream open");
        let (ids, begins) = read(&event.event);
        listed.extend(ids);
        if let Some(token) = event.ack_token().cloned() {
            let outcome = engine.ack(&id, token).await.expect("ack");
            assert_eq!(outcome, bifrost_sync::AckOutcome::Durable);
        }
        if begins {
            break;
        }
    }
    assert_eq!(listed, ids(0..PAGES));
    drop(receiver);
    engine.detach(&id).await.expect("detach");
}
