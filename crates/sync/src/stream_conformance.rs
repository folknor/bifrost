//! Scripted conformance checks for a change stream consumer.
//!
//! Implement [`StreamHarness`] around the same handler and storage you use for
//! a numbered receiver. Substitute a recording sink for the engine's ack calls
//! and [`identity_generation`] for the account's classifier. Use disposable
//! storage. Each check creates a fresh account and leaves its state behind.
//!
//! ```ignore
//! #[tokio::test]
//! async fn projection_conforms() {
//!     let mut harness = MyConsumerHarness::new().await;
//!     bifrost_sync::stream_conformance::run(&mut harness).await.assert_conforms();
//! }
//! ```
//!
//! The scripts sample one receiver in order. They can detect acknowledgements
//! sent before the expected projection is visible to the sink. They cannot
//! establish crash atomicity, concurrent ordering or provider ID classification.

use std::collections::HashSet;

use bifrost_types::{
    AccountId, Checkpoint, FolderId, IdentityGeneration, MembershipScope, ObjectId, TopologyVerdict,
};
use futures::future::BoxFuture;

use crate::{AckToken, MultiplexerEvent, TopologyToken};

mod scripts;

/// A visible email membership in the disposable account.
pub type Edge = (FolderId, ObjectId);

/// Stand-in for `Account::identity_generation` on the suite's opaque ids.
#[must_use]
pub fn identity_generation(id: &ObjectId) -> Option<(MembershipScope, IdentityGeneration)> {
    let generation = match id.0.as_str() {
        "old" | "late" => 9,
        "current" | "fresh" => 2,
        _ => return None,
    };
    Some((
        MembershipScope::Folder(FolderId("inbox".into())),
        IdentityGeneration(vec![generation]),
    ))
}

/// One step, in stream order. The extra steps exercise the consumer's other
/// write path and the end of a numbered subscription.
#[derive(Debug)]
#[non_exhaustive]
pub enum Input {
    Event(MultiplexerEvent),
    /// Attempt an otherwise admissible membership write through the normal
    /// commit-time checks. A refused edge is an observed no-op.
    WriteEdge(Edge),
    /// The receiver closed without another event.
    EndOfStream,
}

/// One call captured by the recording sink.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reply {
    Ack(AckToken),
    Topology(TopologyToken, TopologyVerdict),
}

/// Read this through the committed view at the first ack call, or after the
/// step if there was none. Hold the ack response while sampling, so the
/// saved receipt is still observable. Include all calls made for this step.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Observation {
    pub edges: HashSet<Edge>,
    /// Attempt ids with staged data still eligible to be applied. Ignore
    /// empty stages and any unreachable scratch rows awaiting cleanup.
    pub staged: HashSet<[u8; 16]>,
    /// The scripts publish at most one checkpoint per account.
    pub checkpoint: Option<Checkpoint>,
    /// Decode the persisted receipt, independently of what the sink received.
    pub saved: Option<AckToken>,
    pub replies: Vec<Reply>,
}

/// Adapter to the consumer under test. Return an error if setup, dispatch
/// or inspection failed. A harness error always fails the check.
pub trait StreamHarness {
    /// Select a new account and seed its existing email edges. The first
    /// event supplies namespace bindings before any changes arrive.
    fn start(
        &mut self,
        account: AccountId,
        edges: HashSet<Edge>,
    ) -> BoxFuture<'_, Result<(), String>>;

    /// Process the input and report the actual effects on this account.
    fn apply(&mut self, input: Input) -> BoxFuture<'_, Result<Observation, String>>;
}

/// Stable check ids in run order.
pub const CHECKS: &[&str] = &[
    "sweep",
    "interleaved",
    "empty",
    "abandonment",
    "topology",
    "generations",
];

/// First failing step of each failed script. Every script runs even if a
/// previous one failed.
#[derive(Debug)]
pub struct Report {
    pub results: Vec<(&'static str, Result<(), String>)>,
}

impl Report {
    #[must_use]
    pub fn conforms(&self) -> bool {
        self.results.iter().all(|(_, result)| result.is_ok())
    }

    /// # Panics
    ///
    /// If any script failed.
    pub fn assert_conforms(&self) {
        assert!(self.conforms(), "Change stream consumer failed: {self:#?}");
    }
}

/// Run the script with this id, returning `None` for an unknown id.
pub async fn run_check(harness: &mut dyn StreamHarness, id: &str) -> Option<Result<(), String>> {
    let account = AccountId(format!("bifrost-conformance-{}", uuid::Uuid::new_v4()));
    let script = scripts::build(id, &account)?;
    Some(script.run(harness, account).await)
}

/// Run every script against a fresh account.
pub async fn run(harness: &mut dyn StreamHarness) -> Report {
    let mut results = Vec::new();
    for &id in CHECKS {
        results.push((id, run_check(harness, id).await.expect("registered script")));
    }
    Report { results }
}
