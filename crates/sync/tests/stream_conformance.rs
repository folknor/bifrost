//! Exercise the public adapter from outside the crate. Each defect breaks one
//! consumer operation, so a passing adapter alone cannot green-light the suite.
use std::collections::{HashMap, HashSet};

use bifrost_sync::stream_conformance::{
    self, Edge, Input, Observation, Reply, StreamHarness, identity_generation,
};
use bifrost_sync::{AckKey, AckKeyring, MultiplexerEvent, decode_ack_token, encode_ack_token};
use bifrost_types::{
    AccountId, Change, CursorScope, FolderId, IdentityGeneration, MembershipScope, NamespaceId,
    ObjectId, Rebaseline, RebaselineDomain, ScopeChangeKind, ScopePresence, SyncEvent,
    TopologyEvidence, TopologyVerdict,
};
use futures::future::BoxFuture;

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Defect {
    #[default]
    None,
    Eager,
    Merge,
    IgnoreRemoval,
    StageLive,
    ForgetReceipt,
    DropOnReissue,
    KeepOnCutover,
    KeepOnClose,
    IgnoreUnknown,
    RequireFullDiscovery,
    ForgetBar,
    SkipRetirement,
    AcceptLate,
}

#[derive(Default)]
struct Consumer {
    defect: Defect,
    edges: HashSet<Edge>,
    discovery: Option<[u8; 16]>,
    bindings: HashMap<CursorScope, NamespaceId>,
    barred: HashSet<FolderId>,
    stage: Option<([u8; 16], FolderId, HashSet<ObjectId>)>,
    generations: HashMap<MembershipScope, IdentityGeneration>,
}

impl Consumer {
    fn topology(&mut self, topology: &TopologyEvidence, destructive: bool) -> TopologyVerdict {
        let mut verdict = TopologyVerdict::Reconciled;
        if destructive {
            self.edges.retain(|(folder, _)| {
                let scope = CursorScope::FolderType {
                    folder: folder.clone(),
                    ty: bifrost_types::ObjectType::Email,
                };
                match topology.presence(&scope, &self.bindings[&scope]) {
                    ScopePresence::Absent => {
                        if self.defect != Defect::ForgetBar {
                            self.barred.insert(folder.clone());
                        }
                        false
                    }
                    ScopePresence::Unknown if self.defect != Defect::IgnoreUnknown => {
                        verdict = TopologyVerdict::Unresolved;
                        true
                    }
                    _ => true,
                }
            });
        }
        for (scope, namespace) in topology.scopes() {
            if let CursorScope::FolderType { folder, .. } = scope {
                self.barred.remove(folder);
            }
            self.bindings.insert(scope.clone(), namespace.clone());
        }
        if self.defect == Defect::RequireFullDiscovery && !topology.discovery_complete() {
            return TopologyVerdict::Unresolved;
        }
        verdict
    }

    fn event(&mut self, event: MultiplexerEvent, observed: &mut Observation) {
        let SyncEvent::Batch(batch) = event.event.as_ref() else {
            panic!("expected batch")
        };
        // Only a page that Entries leads belongs to the stage.
        let tagged = batch
            .items
            .iter()
            .any(|item| matches!(item, Change::Rebaseline(Rebaseline::Entries { .. })));
        assert_eq!(batch.checkpoint, event.checkpoint);
        for change in &batch.items {
            match change {
                Change::Rebaseline(Rebaseline::Topology {
                    topology,
                    discovery,
                    ..
                }) => {
                    if self.defect == Defect::DropOnReissue
                        || (self.discovery != Some(*discovery)
                            && self.defect != Defect::KeepOnCutover)
                    {
                        self.stage = None;
                    }
                    self.discovery = Some(*discovery);
                    let token = event.topology_token();
                    let verdict = self.topology(topology, token.is_some());
                    if let Some(token) = token {
                        observed.replies.push(Reply::Topology(token, verdict));
                    }
                }
                Change::Rebaseline(Rebaseline::Begin {
                    attempt,
                    domain: RebaselineDomain::Folder { folder, .. },
                    ..
                }) => {
                    self.stage = Some((*attempt, folder.clone(), HashSet::new()));
                }
                Change::Rebaseline(Rebaseline::Entries { attempt, .. }) => {
                    assert_eq!(self.stage.as_ref().expect("open").0, *attempt);
                }
                Change::Inventory(entry) => {
                    let (_, folder, listed) = self.stage.as_mut().expect("open");
                    listed.insert(entry.id.clone());
                    if self.defect == Defect::Eager {
                        self.edges.insert((folder.clone(), entry.id.clone()));
                    }
                }
                Change::Rebaseline(Rebaseline::Listed(object)) => {
                    let (_, _, listed) = self.stage.as_mut().expect("open");
                    listed.insert(object.id.clone());
                }
                Change::ScopeChange(change) if !tagged => {
                    assert_eq!(change.kind, ScopeChangeKind::Added);
                    let MembershipScope::Folder(folder) = &change.membership else {
                        panic!("expected a folder edge")
                    };
                    self.edges.insert((folder.clone(), change.id.clone()));
                    if self.defect == Defect::StageLive
                        && let Some((_, _, listed)) = &mut self.stage
                    {
                        listed.insert(change.id.clone());
                    }
                }
                Change::ScopeChange(change) if change.kind == ScopeChangeKind::Removed => {
                    if self.defect != Defect::IgnoreRemoval {
                        self.stage.as_mut().expect("open").2.remove(&change.id);
                    }
                }
                Change::Rebaseline(Rebaseline::End {
                    complete, attempt, ..
                }) => {
                    let (open, folder, listed) = self.stage.take().expect("open");
                    assert_eq!(open, *attempt);
                    if *complete {
                        if self.defect != Defect::Merge {
                            self.edges.retain(|(f, _)| *f != folder);
                        }
                        self.edges
                            .extend(listed.into_iter().map(|id| (folder.clone(), id)));
                        observed.checkpoint = batch.checkpoint.clone();
                        let token = event.ack_token().expect("End token");
                        if self.defect != Defect::ForgetReceipt {
                            let keys = AckKeyring::single(AckKey::new(1, [42; 32]));
                            let bytes = encode_ack_token(token, &keys);
                            observed.saved =
                                Some(decode_ack_token(&bytes, &keys).expect("saved receipt"));
                        }
                        observed.replies.push(Reply::Ack(token.clone()));
                    } else {
                        assert!(event.ack_token().is_none());
                    }
                }
                Change::MembershipGeneration(announcement) => {
                    let membership = &announcement.membership;
                    let generation = &announcement.generation;
                    if self.defect != Defect::SkipRetirement {
                        self.edges.retain(|(folder, id)| {
                            MembershipScope::Folder(folder.clone()) != *membership
                                || identity_generation(id)
                                    == Some((membership.clone(), generation.clone()))
                        });
                    }
                    self.generations
                        .insert(membership.clone(), generation.clone());
                }
                _ => panic!("unexpected change"),
            }
        }
    }
}

impl StreamHarness for Consumer {
    fn start(&mut self, _: AccountId, edges: HashSet<Edge>) -> BoxFuture<'_, Result<(), String>> {
        *self = Self {
            edges,
            defect: self.defect,
            ..Self::default()
        };
        Box::pin(async { Ok(()) })
    }

    fn apply(&mut self, input: Input) -> BoxFuture<'_, Result<Observation, String>> {
        Box::pin(async move {
            let mut observed = Observation::default();
            match input {
                Input::Event(event) => self.event(event, &mut observed),
                Input::EndOfStream => {
                    if self.defect != Defect::KeepOnClose {
                        self.stage = None;
                    }
                }
                Input::WriteEdge((folder, id)) => {
                    let membership = MembershipScope::Folder(folder.clone());
                    let allowed = self.generations.get(&membership).is_none_or(|g| {
                        identity_generation(&id) == Some((membership.clone(), g.clone()))
                    });
                    if !self.barred.contains(&folder)
                        && (allowed || self.defect == Defect::AcceptLate)
                    {
                        self.edges.insert((folder, id));
                    }
                }
                _ => panic!("unexpected input"),
            }
            observed.edges.clone_from(&self.edges);
            if let Some((attempt, _, listed)) = &self.stage
                && !listed.is_empty()
            {
                observed.staged.insert(*attempt);
            }
            Ok(observed)
        })
    }
}

#[tokio::test]
async fn stream_conformance_accepts_a_consumer_and_reports_each_script() {
    let mut consumer = Consumer::default();
    let report = stream_conformance::run(&mut consumer).await;
    report.assert_conforms();
    assert_eq!(report.results.len(), 6);
    assert!(
        stream_conformance::run_check(&mut consumer, "missing")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn stream_conformance_rejects_each_defect_at_its_first_observable_step() {
    for (defect, script, step) in [
        (Defect::Eager, "sweep", "stage additions and removals"),
        (Defect::Merge, "sweep", "complete End"),
        (Defect::Merge, "empty", "complete End"),
        (
            Defect::StageLive,
            "interleaved",
            "live data during the sweep",
        ),
        (Defect::Merge, "interleaved", "complete End"),
        (Defect::IgnoreRemoval, "sweep", "complete End"),
        (Defect::ForgetReceipt, "sweep", "complete End"),
        (Defect::DropOnReissue, "sweep", "same discovery"),
        (Defect::KeepOnCutover, "abandonment", "new discovery"),
        (Defect::KeepOnClose, "abandonment", "stream closed"),
        (
            Defect::IgnoreUnknown,
            "topology",
            "remove absent and retain unknown",
        ),
        (Defect::ForgetBar, "topology", "absent folder stays barred"),
        (
            Defect::RequireFullDiscovery,
            "topology",
            "authoritative family omits shared",
        ),
        (Defect::SkipRetirement, "generations", "retire old ids"),
        (Defect::AcceptLate, "generations", "late stale write"),
    ] {
        let mut consumer = Consumer {
            defect,
            ..Consumer::default()
        };
        let failure = stream_conformance::run_check(&mut consumer, script)
            .await
            .expect("script")
            .expect_err(step);
        assert!(failure.starts_with(step), "{script}: {failure}");
    }
}
