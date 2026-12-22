use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use bifrost_types::{
    AccountId, Batch, Change, ChangeCursor, Checkpoint, CursorScope, Fingerprint, FolderId,
    IdentityGeneration, InventoryEntry, ListedObject, MembershipGeneration, MembershipScope,
    NamespaceDisposition, NamespaceFamily, NamespaceId, ObjectId, ObjectType, OpaqueChangeState,
    PageBoundary, PayloadVersion, ProtocolKind, Rebaseline, RebaselineDomain, RebaselineNamespace,
    ScopeChange, ScopeChangeKind, ServerVersion, SyncEvent, TopologyEvidence, TopologyVerdict,
    TraitEnvelopeVersion,
};
use uuid::Uuid;

use super::{Edge, Input, Observation, Reply, StreamHarness};
use crate::cursor::coverage::{EndSettlement, LineageClaim};
use crate::cursor::{ChainPosition, CoverageClaim};
use crate::engine::writer::rebaseline::end_event;
use crate::{EventScope, LaneGeneration, MultiplexerEvent, PendingCoverage};

struct Step {
    name: &'static str,
    input: Input,
    expected: Observation,
}

pub(super) struct Script {
    seed: HashSet<Edge>,
    steps: Vec<Step>,
}

impl Script {
    fn new(seed: &[Edge]) -> Self {
        Self {
            seed: seed.iter().cloned().collect(),
            steps: Vec::new(),
        }
    }

    fn step(
        &mut self,
        name: &'static str,
        input: Input,
        edges: &[Edge],
        staged: &[Uuid],
    ) -> &mut Observation {
        self.steps.push(Step {
            name,
            input,
            expected: Observation {
                edges: edges.iter().cloned().collect(),
                staged: staged.iter().map(|id| *id.as_bytes()).collect(),
                ..Observation::default()
            },
        });
        &mut self.steps.last_mut().expect("just pushed").expected
    }

    pub(super) async fn run(
        self,
        harness: &mut dyn StreamHarness,
        account: AccountId,
    ) -> Result<(), String> {
        harness
            .start(account, self.seed)
            .await
            .map_err(|e| format!("setup: {e}"))?;
        for Step {
            name,
            input,
            expected,
        } in self.steps
        {
            let actual = harness
                .apply(input)
                .await
                .map_err(|e| format!("{name}: {e}"))?;
            if actual != expected {
                return Err(format!(
                    "{name}: expected {expected:?}, received {actual:?}"
                ));
            }
        }
        Ok(())
    }
}

pub(super) fn build(id: &str, account: &AccountId) -> Option<Script> {
    Some(match id {
        "sweep" => sweep(account),
        "interleaved" => interleaved(account),
        "empty" => empty(account),
        "abandonment" => abandonment(),
        "topology" => topology(),
        "generations" => generations(),
        _ => return None,
    })
}

fn edge(folder: &str, id: &str) -> Edge {
    (FolderId(folder.into()), ObjectId::from(id))
}

fn mail(folder: &str) -> CursorScope {
    CursorScope::FolderType {
        folder: FolderId(folder.into()),
        ty: ObjectType::Email,
    }
}

fn page(scope: EventScope, items: Vec<Change>) -> Input {
    Input::Event(MultiplexerEvent::unacked(
        scope,
        Arc::new(SyncEvent::Batch(Batch {
            items,
            page_boundary: PageBoundary::Page,
            server_latency: Duration::ZERO,
            bytes_in: 0,
            checkpoint: None,
        })),
    ))
}

fn namespace(key: &str, discovered: Vec<CursorScope>) -> RebaselineNamespace {
    RebaselineNamespace {
        namespace: NamespaceId {
            family: NamespaceFamily("mail".into()),
            key: key.into(),
        },
        discovered,
        disposition: NamespaceDisposition::Complete,
    }
}

fn marker(discovery: Uuid, demand: Option<Uuid>, namespaces: Vec<RebaselineNamespace>) -> Input {
    page(
        EventScope::Account,
        vec![Change::Rebaseline(Rebaseline::Topology {
            demand: demand.map(Uuid::into_bytes),
            discovery: discovery.into_bytes(),
            issuance: Uuid::new_v4().into_bytes(),
            topology: TopologyEvidence {
                namespaces,
                authoritative_families: vec![NamespaceFamily("mail".into())],
                families_complete: true,
            },
        })],
    )
}

fn verdict(input: &Input, answer: TopologyVerdict) -> Reply {
    let Input::Event(event) = input else {
        unreachable!()
    };
    Reply::Topology(event.topology_token().expect("destructive marker"), answer)
}

fn folders() -> Vec<RebaselineNamespace> {
    vec![namespace("primary", vec![mail("inbox"), mail("archive")])]
}

fn begin(demand: Uuid, attempt: Uuid) -> Input {
    page(
        EventScope::Cursor(mail("inbox")),
        vec![Change::Rebaseline(Rebaseline::Begin {
            demand: demand.into_bytes(),
            attempt: attempt.into_bytes(),
            domain: RebaselineDomain::Folder {
                folder: FolderId("inbox".into()),
                ty: ObjectType::Email,
            },
        })],
    )
}

fn entries(demand: Uuid, attempt: Uuid, ids: &[&str], removed: &[&str]) -> Input {
    let scope = mail("inbox");
    let mut items = vec![Change::Rebaseline(Rebaseline::Entries {
        demand: demand.into_bytes(),
        attempt: attempt.into_bytes(),
    })];
    let listed = ids
        .iter()
        .map(|&id| InventoryEntry {
            id: ObjectId::from(id),
            memberships: vec![MembershipScope::Folder(FolderId("inbox".into()))],
            blob_id: None,
            fingerprint: Fingerprint {
                server_version: ServerVersion::Unavailable,
                size: None,
                flags_hash: 0,
            },
            thread_id: None,
            message_id: None,
            references: Vec::new(),
            in_reply_to: None,
        })
        .collect::<Vec<_>>();
    items.extend(crate::inventory_walk::listed(&listed));
    let removed = removed
        .iter()
        .copied()
        .map(ObjectId::from)
        .collect::<Vec<_>>();
    items.extend(crate::inventory_walk::removals(&scope, &removed).expect("folder projection"));
    page(EventScope::Cursor(scope), items)
}

// Use the writer's End and publication path so a consumer can persist and
// decode the real receipt, including its account and settlement identities.
fn complete(account: &AccountId, demand: Uuid, attempt: Uuid) -> MultiplexerEvent {
    let scope = mail("inbox");
    let checkpoint = Checkpoint::Change(ChangeCursor {
        scope: scope.clone(),
        server_state: OpaqueChangeState {
            protocol: ProtocolKind::Graph,
            envelope_version: PayloadVersion::new(1),
            bytes: b"rebased".to_vec(),
        },
        advanced_through: None,
        envelope_version: TraitEnvelopeVersion::new(bifrost_types::CHANGE_CURSOR_ENVELOPE_VERSION),
    });
    let mut coverage = PendingCoverage::new();
    coverage.account = Some(account.clone());
    let token = coverage
        .register_end_splice(
            checkpoint.clone(),
            CoverageClaim {
                lane_generation: Some(LaneGeneration::default()),
                reports: Default::default(),
                generation: coverage.next_generation(),
            },
            PendingCoverage::initial_fence(),
            &LineageClaim::Current,
            ChainPosition::start(None).next(),
            EndSettlement {
                demand: demand.into_bytes(),
                attempt: attempt.into_bytes(),
            },
        )
        .expect("fresh scope");
    end_event(&scope, demand, attempt, true, Some(token), Some(checkpoint))
}

fn finish(script: &mut Script, account: &AccountId, demand: Uuid, attempt: Uuid, edges: &[Edge]) {
    let end = complete(account, demand, attempt);
    let token = end.ack_token().expect("complete End").clone();
    let expected = script.step("complete End", Input::Event(end), edges, &[]);
    expected.checkpoint = token.checkpoint().cloned();
    expected.saved = Some(token.clone());
    expected.replies.push(Reply::Ack(token));
}

fn empty(account: &AccountId) -> Script {
    let seed = [edge("archive", "untouched"), edge("inbox", "gone")];
    let mut script = Script::new(&seed);
    let demand = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    script.step(
        "bootstrap",
        marker(Uuid::new_v4(), None, folders()),
        &seed,
        &[],
    );
    script.step("begin", begin(demand, attempt), &seed, &[]);
    // The sweep still has authority when there was no Entries page.
    finish(&mut script, account, demand, attempt, &seed[..1]);
    script
}

fn sweep(account: &AccountId) -> Script {
    let seed = [
        edge("inbox", "unseen"),
        edge("archive", "unseen"),
        edge("inbox", "removed"),
        edge("inbox", "kept"),
    ];
    let mut script = Script::new(&seed);
    let discovery = Uuid::new_v4();
    let demand = Uuid::new_v4();
    let first = Uuid::new_v4();
    script.step("bootstrap", marker(discovery, None, folders()), &seed, &[]);
    script.step("begin", begin(demand, first), &seed, &[]);
    script.step(
        "stage additions and removals",
        entries(demand, first, &["abandoned"], &["kept"]),
        &seed,
        &[first],
    );
    script.step(
        "incomplete End",
        Input::Event(end_event(&mail("inbox"), demand, first, false, None, None)),
        &seed,
        &[],
    );

    let retry = Uuid::new_v4();
    script.step("retry", begin(demand, retry), &seed, &[]);
    script.step(
        "first page",
        entries(demand, retry, &["new", "removed"], &[]),
        &seed,
        &[retry],
    );
    let reissue = marker(discovery, Some(Uuid::new_v4()), folders());
    let reply = verdict(&reissue, TopologyVerdict::Reconciled);
    script
        .step("same discovery", reissue, &seed, &[retry])
        .replies
        .push(reply);
    script.step(
        "later page removes a sighting",
        entries(demand, retry, &["kept"], &["removed"]),
        &seed,
        &[retry],
    );

    finish(
        &mut script,
        account,
        demand,
        retry,
        &[
            edge("archive", "unseen"),
            edge("inbox", "kept"),
            edge("inbox", "new"),
        ],
    );
    script
}

/// Live data runs beside a sweep. It reaches the projection at once and never
/// the stage, the End replaces what it wrote, and the changes after the End
/// decide what still stands.
fn interleaved(account: &AccountId) -> Script {
    let live = |id: &str| {
        page(
            EventScope::Cursor(mail("inbox")),
            vec![Change::ScopeChange(ScopeChange {
                id: ObjectId::from(id),
                membership: MembershipScope::Folder(FolderId("inbox".into())),
                kind: ScopeChangeKind::Added,
            })],
        )
    };
    let seed = [edge("inbox", "kept")];
    let mut script = Script::new(&seed);
    let demand = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    script.step(
        "bootstrap",
        marker(Uuid::new_v4(), None, folders()),
        &seed,
        &[],
    );
    script.step("begin", begin(demand, attempt), &seed, &[]);
    let arrived = [seed[0].clone(), edge("inbox", "arrived")];
    script.step("live data during the sweep", live("arrived"), &arrived, &[]);
    let listed = ["kept", "listed"].map(|id| {
        Change::Rebaseline(Rebaseline::Listed(ListedObject {
            id: ObjectId::from(id),
            thread_id: None,
            memberships: vec![MembershipScope::Folder(FolderId("inbox".into()))],
            flags: Default::default(),
        }))
    });
    let mut items = vec![Change::Rebaseline(Rebaseline::Entries {
        demand: demand.into_bytes(),
        attempt: attempt.into_bytes(),
    })];
    items.extend(listed);
    script.step(
        "stage listed objects",
        page(EventScope::Cursor(mail("inbox")), items),
        &arrived,
        &[attempt],
    );
    let both = [
        arrived[0].clone(),
        arrived[1].clone(),
        edge("inbox", "arrived later"),
    ];
    script.step(
        "live data beside a stage",
        live("arrived later"),
        &both,
        &[attempt],
    );
    let swept = [seed[0].clone(), edge("inbox", "listed")];
    finish(&mut script, account, demand, attempt, &swept);
    script.step(
        "live data after the End",
        live("arrived"),
        &[swept[0].clone(), swept[1].clone(), arrived[1].clone()],
        &[],
    );
    script
}

fn abandonment() -> Script {
    let seed = [edge("inbox", "held")];
    let mut script = Script::new(&seed);
    let demand = Uuid::new_v4();
    for name in ["bootstrap", "new discovery"] {
        let attempt = Uuid::new_v4();
        script.step(name, marker(Uuid::new_v4(), None, folders()), &seed, &[]);
        script.step("begin", begin(demand, attempt), &seed, &[]);
        script.step(
            "stage",
            entries(demand, attempt, &["pending"], &["held"]),
            &seed,
            &[attempt],
        );
    }
    script.step("stream closed", Input::EndOfStream, &seed, &[]);
    script
}

fn topology() -> Script {
    let seed = [
        edge("inbox", "held"),
        edge("archive", "held"),
        edge("team", "shared"),
    ];
    let mut script = Script::new(&seed);
    let mut initial = folders();
    initial.push(namespace("shared", vec![mail("team")]));
    script.step(
        "record bindings",
        marker(Uuid::new_v4(), None, initial),
        &seed,
        &[],
    );

    let discovery = Uuid::new_v4();
    let demand = Uuid::new_v4();
    let primary = namespace("primary", vec![mail("inbox")]);
    let mut shared = namespace("shared", vec![]);
    shared.disposition = NamespaceDisposition::Incomplete(Vec::new());
    let evidence = vec![primary.clone(), shared];
    script.step(
        "provenance alone cannot delete",
        marker(discovery, None, evidence.clone()),
        &seed,
        &[],
    );
    let destructive = marker(discovery, Some(demand), evidence);
    let reply = verdict(&destructive, TopologyVerdict::Unresolved);
    script
        .step(
            "remove absent and retain unknown",
            destructive,
            &[seed[0].clone(), seed[2].clone()],
            &[],
        )
        .replies
        .push(reply);
    // Discovery still has a gap, but the consumer holds nothing there.
    // Only the projection decides the consumer's verdict.
    let mut other = namespace("other", vec![]);
    other.disposition = NamespaceDisposition::Incomplete(Vec::new());
    let next = marker(Uuid::new_v4(), Some(demand), vec![primary, other]);
    let reply = verdict(&next, TopologyVerdict::Reconciled);
    script
        .step("authoritative family omits shared", next, &seed[..1], &[])
        .replies
        .push(reply);
    script.step(
        "absent folder stays barred",
        Input::WriteEdge(edge("archive", "held")),
        &seed[..1],
        &[],
    );
    script.step(
        "folder listed again",
        marker(Uuid::new_v4(), None, folders()),
        &seed[..1],
        &[],
    );
    script.step(
        "listed folder accepts writes",
        Input::WriteEdge(edge("archive", "held")),
        &seed[..2],
        &[],
    );
    script
}

fn generations() -> Script {
    let seed = [
        edge("archive", "sibling"),
        edge("inbox", "current"),
        edge("inbox", "old"),
    ];
    let mut script = Script::new(&seed);
    let inbox = FolderId("inbox".into());
    let scope = CursorScope::Folder(inbox.clone());
    let namespaces = vec![namespace(
        "primary",
        vec![
            scope.clone(),
            CursorScope::Folder(FolderId("archive".into())),
        ],
    )];
    script.step(
        "bootstrap",
        marker(Uuid::new_v4(), None, namespaces),
        &seed,
        &[],
    );
    let announcement = Change::MembershipGeneration(MembershipGeneration {
        membership: MembershipScope::Folder(inbox),
        generation: IdentityGeneration(vec![2]),
    });
    script.step(
        "retire old ids",
        page(EventScope::Cursor(scope), vec![announcement]),
        &seed[..2],
        &[],
    );
    script.step(
        "late stale write",
        Input::WriteEdge(edge("inbox", "late")),
        &seed[..2],
        &[],
    );
    script.step(
        "unclassified write",
        Input::WriteEdge(edge("inbox", "unknown")),
        &seed[..2],
        &[],
    );
    let fresh = edge("inbox", "fresh");
    script.step(
        "current write",
        Input::WriteEdge(fresh.clone()),
        &[seed[0].clone(), seed[1].clone(), fresh],
        &[],
    );
    script
}
