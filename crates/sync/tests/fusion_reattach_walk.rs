//! A scope established by inventory fusion is not inventoried a second time
//! by the backfill orchestrator on the next attach.
//!
//! Fusion's walk IS the scope's inventory: every id it found reached the
//! consumer as `Created` before the establishing change cursor became durable.
//! The next attach finds that cursor, so the scope is `Ready` rather than
//! deferred, and the backfill orchestrator decides whether to walk it from the
//! backfill lane alone. Without a durable completion record for the fused walk,
//! the scope is walked again in full and every id is announced a second time.

mod common;

use std::sync::Arc;
use std::time::Duration;

use bifrost_sync::{CheckpointStore, InMemoryCheckpointStore, SyncEngine};
use bifrost_types::{
    AccountFactory, AccountId, Checkpoint, CoverageDomain, CursorEstablishment, CursorScope,
    Fingerprint, InventoryBatch, InventoryCompletion, InventoryCoverageReport, InventoryEntry,
    InventoryEvent, ObjectId, PageBoundary, PartitionEnd, ServerVersion, SyncEvent,
};
use common::cursor_for;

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

fn fused_account(scope: &CursorScope, end: PartitionEnd) -> common::StubAccount {
    let mut account = common::StubAccount::new(vec![scope.clone()]);
    account.establishment = |_| CursorEstablishment::EstablishViaInventory;
    account.inventory_hook = Some(Arc::new(move |scope| {
        vec![
            InventoryEvent::Batch(
                InventoryBatch::try_new(
                    vec![entry("m-1"), entry("m-2")],
                    PageBoundary::Final,
                    Duration::ZERO,
                    0,
                    None,
                    InventoryCoverageReport::complete(CoverageDomain::full(scope.clone())),
                )
                .expect("a Final page with no checkpoint is boundary-valid"),
            ),
            InventoryEvent::Done(InventoryCompletion::complete(
                CoverageDomain::full(scope.clone()),
                Some(Checkpoint::Change(cursor_for(scope, b"fused"))),
                end,
            )),
        ]
    }));
    // The backfill walk, if one happens, sees the same two ids.
    account.partition_hook = Some(Arc::new(|scope, _partition| {
        vec![
            InventoryEvent::Batch(
                InventoryBatch::try_new(
                    vec![entry("m-1"), entry("m-2")],
                    PageBoundary::Final,
                    Duration::ZERO,
                    0,
                    None,
                    InventoryCoverageReport::complete(CoverageDomain::full(scope.clone())),
                )
                .expect("a Final page with no checkpoint is boundary-valid"),
            ),
            InventoryEvent::Done(InventoryCompletion::complete(
                CoverageDomain::full(scope.clone()),
                None,
                PartitionEnd::Exhausted,
            )),
        ]
    }));
    account
}

/// Drain the stream until it goes idle, acknowledging every checkpoint, and
/// return the number of item-bearing batches seen.
async fn drain_and_ack(
    engine: &SyncEngine,
    id: &AccountId,
    receiver: &mut bifrost_sync::delivery::ChangesReceiver,
) -> usize {
    let mut item_batches = 0;
    while let Ok(event) = tokio::time::timeout(Duration::from_secs(60), receiver.recv()).await {
        let event = event.expect("stream stays open");
        // The topology marker is engine bookkeeping, not an announced id.
        if let SyncEvent::Batch(batch) = event.event.as_ref()
            && !batch.items.is_empty()
            && !batch
                .items
                .iter()
                .all(|item| matches!(item, bifrost_types::Change::Rebaseline(_)))
        {
            item_batches += 1;
        }
        if event.checkpoint.is_some() {
            assert_eq!(
                engine
                    .ack(id, event.ack_token().cloned().expect("ack token"))
                    .await
                    .expect("ack"),
                bifrost_sync::AckOutcome::Durable,
            );
        }
    }
    item_batches
}

/// Attach once, let fusion establish the scope and acknowledge everything,
/// detach, attach again over the same store; answer the second account and the
/// number of item-bearing batches the second attach announced.
async fn reattach_after_fusion(end: PartitionEnd) -> (Arc<common::StubAccount>, usize) {
    let scope = CursorScope::Type(bifrost_types::ObjectType::Email);
    let id = AccountId("fused-reattach".into());
    let store = Arc::new(InMemoryCheckpointStore::default());
    let engine = SyncEngine::builder(Arc::clone(&store) as Arc<dyn CheckpointStore>)
        .build()
        .expect("engine");
    for (round, account) in [fused_account(&scope, end), fused_account(&scope, end)]
        .into_iter()
        .enumerate()
    {
        let account = Arc::new(account);
        let factory: Arc<dyn AccountFactory> =
            Arc::new(common::StubFactory::queue(vec![Arc::clone(&account)]));
        engine.attach(id.clone(), factory).await.expect("attach");
        let mut receiver = engine.account_changes_stream(&id).expect("subscribe");
        let announced = drain_and_ack(&engine, &id, &mut receiver).await;
        drop(receiver);
        engine.detach(&id).await.expect("detach");
        if round == 1 {
            return (account, announced);
        }
    }
    unreachable!("two rounds")
}

/// A fusion walk that does not declare the scope exhausted proves nothing a
/// backfill walk would, so the next attach still walks it.
#[tokio::test(start_paused = true)]
async fn a_fused_scope_not_proved_exhausted_is_still_walked_on_the_next_attach() {
    let (second, announced) = reattach_after_fusion(PartitionEnd::MoreBeyond).await;
    assert_eq!(second.walked_partitions().len(), 1, "the scope is walked");
    assert_eq!(announced, 1);
}

/// Neither scope supports a rebaseline sweep. Only the position whose
/// continuation covers the prefix can earn completion. The protocol tags
/// deliberately suggest the opposite answer in both cases.
#[tokio::test(start_paused = true)]
async fn resume_prefix_proof_controls_both_demand_and_completion() {
    let covered = CursorScope::Folder(bifrost_types::FolderId("covered".into()));
    let exposed = CursorScope::Folder(bifrost_types::FolderId("exposed".into()));
    let id = AccountId("prefix".into());
    let store = Arc::new(InMemoryCheckpointStore::default());
    let fence = store.claim_attachment(&id).await.expect("seed");
    let mut position = cursor_for(&exposed, b"page");
    position.server_state.protocol = bifrost_types::ProtocolKind::Imap;
    for cursor in [cursor_for(&covered, b"page"), position] {
        store
            .put_change_cursor(&id, fence, cursor)
            .await
            .expect("seed");
    }
    let mut account = fused_account(&covered, PartitionEnd::Exhausted);
    account.scopes.push(exposed.clone());
    account.resume_inventory = true;
    account.resume_inventory_state = Some(b"page");
    account.inventory_resume_covers_prefix = |cursor| {
        cursor.server_state.bytes == b"page"
            && matches!(&cursor.scope, CursorScope::Folder(folder) if folder.0 == "covered")
    };
    let engine = SyncEngine::builder(Arc::clone(&store) as Arc<dyn CheckpointStore>)
        .build()
        .expect("engine");
    let factory = Arc::new(common::StubFactory::queue(vec![Arc::new(account)]));
    engine.attach(id.clone(), factory).await.expect("attach");
    let demands = engine.rebaseline_demands(&id).await.expect("demands");
    let mut receiver = engine.account_changes_stream(&id).expect("subscribe");
    drain_and_ack(&engine, &id, &mut receiver).await;
    engine.detach(&id).await.expect("detach");
    for scope in [&covered, &exposed] {
        assert_eq!(
            store.get_change_cursor(&id, scope).await.expect("cursor"),
            Some(cursor_for(scope, b"fused"))
        );
        assert_eq!(
            store
                .get_backfill(&id, scope)
                .await
                .expect("completion")
                .is_some(),
            scope == &covered,
            "{scope:?}"
        );
    }
    assert_eq!(demands.len(), 1);
    assert_eq!(
        demands[0].target,
        bifrost_sync::RebaselineTarget::Scope(exposed)
    );
    assert_eq!(
        demands[0].reason,
        bifrost_sync::RebaselineReason::UntrustedInventoryResume
    );
}

/// A fusion walk interrupted after an acknowledged page position continues from
/// it at the next attach, and once the continued walk's end is acknowledged the
/// scope is complete: the attach after that lists nothing.
///
/// Ablations: keeping the restart intent of the acknowledged page retires its
/// row, and the second attach starts over; withholding the completion marker
/// from a continued walk has the third attach list the scope again.
#[tokio::test(start_paused = true)]
async fn an_interrupted_fusion_walk_continues_at_the_next_attach_and_completes() {
    const PAGE: &[u8] = b"page-1";
    let scope = CursorScope::Folder(bifrost_types::FolderId("inbox".into()));
    let id = AccountId("fused-resume".into());
    let store = Arc::new(InMemoryCheckpointStore::default());
    let engine = SyncEngine::builder(Arc::clone(&store) as Arc<dyn CheckpointStore>)
        .build()
        .expect("engine");
    let account = |hook: common::InventoryHook| {
        let mut account = fused_account(&scope, PartitionEnd::Exhausted);
        account.resume_inventory = true;
        account.resume_inventory_state = Some(PAGE);
        account.inventory_hook = Some(hook);
        // The rebaseline demand a resume of this protocol leaves owed is what
        // answers for changes behind the resume point.
        account.rebaseline_hook = Some(Arc::new(|cursor| {
            vec![InventoryEvent::Done(InventoryCompletion::complete(
                CoverageDomain::full(cursor.scope.clone()),
                Some(Checkpoint::Change(cursor_for(&cursor.scope, b"rebased"))),
                PartitionEnd::Exhausted,
            ))]
        }));
        Arc::new(account)
    };
    let page = |id: &'static str, checkpoint: Option<&'static [u8]>| {
        move |scope: &CursorScope| {
            InventoryEvent::Batch(
                InventoryBatch::try_new(
                    vec![entry(id)],
                    PageBoundary::Page,
                    Duration::ZERO,
                    0,
                    checkpoint.map(|state| Checkpoint::Change(cursor_for(scope, state))),
                    InventoryCoverageReport::complete(CoverageDomain::full(scope.clone())),
                )
                .expect("a page boundary"),
            )
        }
    };
    // The first walk ends without an end after its first page.
    let first = account(Arc::new(move |scope| vec![page("m-1", Some(PAGE))(scope)]));
    let rest: common::InventoryHook = Arc::new(move |scope| {
        vec![
            page("m-2", None)(scope),
            InventoryEvent::Done(InventoryCompletion::complete(
                CoverageDomain::full(scope.clone()),
                Some(Checkpoint::Change(cursor_for(scope, b"fused"))),
                PartitionEnd::Exhausted,
            )),
        ]
    });
    let second = account(Arc::clone(&rest));
    let third = account(rest);
    for account in [&first, &second, &third] {
        let factory: Arc<dyn AccountFactory> =
            Arc::new(common::StubFactory::queue(vec![Arc::clone(account)]));
        engine.attach(id.clone(), factory).await.expect("attach");
        let mut receiver = engine.account_changes_stream(&id).expect("subscribe");
        while let Ok(event) = tokio::time::timeout(Duration::from_secs(20), receiver.recv()).await {
            let event = event.expect("stream stays open");
            let page_reached = matches!(
                &event.checkpoint,
                Some(Checkpoint::Change(cursor)) if cursor.server_state.bytes == PAGE
            );
            if let Some(token) = event.ack_token().cloned() {
                let _ = engine.ack(&id, token).await.expect("ack");
            }
            if page_reached {
                // The client closes here, before the walk is retried.
                break;
            }
        }
        engine.detach(&id).await.expect("detach");
        drop(receiver);
    }
    let resumes = |account: &common::StubAccount| {
        account
            .inventory_resume_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    };
    assert_eq!(resumes(&second), 1, "the walk continues from its position");
    assert!(second.inventory_opened.lock().expect("lock").is_empty());
    assert_eq!(resumes(&third), 0);
    assert!(third.inventory_opened.lock().expect("lock").is_empty());
    assert_eq!(third.walked_partitions(), Vec::new());
}

#[tokio::test(start_paused = true)]
async fn a_fused_scope_is_not_walked_again_on_the_next_attach() {
    let scope = CursorScope::Type(bifrost_types::ObjectType::Email);
    let id = AccountId("fused-reattach".into());
    let store = Arc::new(InMemoryCheckpointStore::default());
    let engine = SyncEngine::builder(Arc::clone(&store) as Arc<dyn CheckpointStore>)
        .build()
        .expect("engine");

    let first = Arc::new(fused_account(&scope, PartitionEnd::Exhausted));
    let factory: Arc<dyn AccountFactory> =
        Arc::new(common::StubFactory::queue(vec![Arc::clone(&first)]));
    engine.attach(id.clone(), factory).await.expect("attach");
    let mut receiver = engine.account_changes_stream(&id).expect("subscribe");
    let announced = drain_and_ack(&engine, &id, &mut receiver).await;
    assert_eq!(announced, 1, "fusion announces the inventory once");
    assert_eq!(
        store.get_change_cursor(&id, &scope).await.expect("read"),
        Some(cursor_for(&scope, b"fused")),
        "fusion established the scope durably"
    );
    assert!(
        first.walked_partitions().is_empty(),
        "the attach whose fusion walked the scope does not backfill it"
    );
    drop(receiver);
    engine.detach(&id).await.expect("detach");

    let second = Arc::new(fused_account(&scope, PartitionEnd::Exhausted));
    let factory: Arc<dyn AccountFactory> =
        Arc::new(common::StubFactory::queue(vec![Arc::clone(&second)]));
    engine.attach(id.clone(), factory).await.expect("reattach");
    let mut receiver = engine.account_changes_stream(&id).expect("resubscribe");
    let announced = drain_and_ack(&engine, &id, &mut receiver).await;
    assert_eq!(
        second.walked_partitions(),
        Vec::new(),
        "the fused scope's inventory is not walked again on the next attach"
    );
    assert_eq!(announced, 0, "no id is announced a second time");
    assert_eq!(
        second
            .inventory_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the scope is not re-established either"
    );
    drop(receiver);
    engine.detach(&id).await.expect("detach");
}
