//! Cursor and scope types for the Account trait.
//!
//! Two distinct concepts that protocols disagree about: what a cursor
//! tracks (`CursorScope`) and what containers an object belongs to
//! (`MembershipScope`). Keeping them as separate enums is the difference
//! between an engine that can multiplex four protocols and one that
//! pretends one of them does not exist.

mod topology;
pub use topology::{RemovalProjection, ScopeShapes};

use std::borrow::Cow;

use crate::ids::{FolderId, LabelId, MailboxId, PrincipalId, QueryId};

/// Protocol-owned payload layout. Deliberately distinct from the trait envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PayloadVersion(u32);

impl PayloadVersion {
    #[must_use]
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Trait-owned ChangeCursor and BackfillCheckpoint layout.
/// Both use the same outer storage envelope and migration axis. Payload
/// revisions are independent and cannot be substituted for this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TraitEnvelopeVersion(u32);

impl TraitEnvelopeVersion {
    #[must_use]
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Current layout version of the trait-owned [`ChangeCursor`] envelope.
pub const CHANGE_CURSOR_ENVELOPE_VERSION: u32 = 1;

/// A cursor was minted for a different trait-owned envelope layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChangeCursorEnvelopeMismatch {
    pub expected: u32,
    pub found: u32,
}

/// What does a change cursor track?
///
/// - Gmail: `Account` (singleton historyId).
/// - JMAP: `Type(ObjectType)` per typed object; `Query(QueryId)` for
///   `queryChanges` cursors.
/// - IMAP: `Folder(FolderId)` (per-folder modseq).
/// - Graph: `FolderType { folder, ty }` (delta is per-folder per-type).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CursorScope {
    Account,
    Type(ObjectType),
    Query(QueryId),
    Folder(FolderId),
    /// A collection qualified by object type. DAV uses Contact and CalendarEvent
    /// so a collection URL cannot claim an IMAP mailbox or the other dialect.
    FolderType {
        folder: FolderId,
        ty: ObjectType,
    },
}

/// Container membership or ownership annotation carried by an object.
///
/// Distinct from `CursorScope` because a single message can sit in many
/// labels or mailboxes simultaneously even when the change cursor for
/// that account is account-wide.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MembershipScope {
    Folder(FolderId),
    Label(LabelId),
    Mailbox(MailboxId),
    /// Ownership annotation, never a container or lifecycle cursor identity.
    Owner(PrincipalId),
    Query(QueryId),
}

/// Object type tag for type-scoped cursors and discovery.
///
/// Open-ended; `#[non_exhaustive]` so a future protocol that exposes a
/// novel object type does not break consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ObjectType {
    Email,
    Mailbox,
    Thread,
    Contact,
    EmailSubmission,
    /// Calendar events across all providers, including Graph calendarView.
    /// An enterprise calendar has one sync identity regardless of protocol.
    CalendarEvent,
    ContactGroup,
}

/// Which protocol minted an opaque cursor. Tagged so a JMAP cursor
/// cannot be silently handed to the Graph impl on dispatch.
///
/// This is narrower than `Protocol`: submission and auxiliary APIs do not
/// mint change cursors. Convert with `Protocol::from` for error metadata;
/// storage tags belong to each versioned codec, not to that conversion.
/// It is deliberately not folded into `Protocol`: as a cursor's provenance
/// it must not be able to name SMTP, EWS or an unknown protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProtocolKind {
    Jmap,
    Imap,
    Gmail,
    CardDav,
    CalDav,
    Graph,
}

impl From<ProtocolKind> for crate::Protocol {
    fn from(protocol: ProtocolKind) -> Self {
        // Both vocabularies live here so a new cursor protocol must choose
        // its error identity instead of falling through an external wildcard.
        match protocol {
            ProtocolKind::Jmap => Self::Jmap,
            ProtocolKind::Imap => Self::Imap,
            ProtocolKind::Gmail => Self::Gmail,
            ProtocolKind::CardDav => Self::CardDav,
            ProtocolKind::CalDav => Self::CalDav,
            ProtocolKind::Graph => Self::Graph,
        }
    }
}

/// Concrete opaque cursor state. `protocol` and `envelope_version`
/// let the protocol impl reject a cursor minted for a different
/// protocol or an older schema.
///
/// Note on `envelope_version`: this field versions the layout of
/// `bytes` (the protocol-owned cursor payload). `ChangeCursor` carries
/// its own `envelope_version` versioning the enclosing
/// `ChangeCursor` struct layout (e.g. whether `advanced_through` is
/// present, what type aliases compose into the cursor). The two are
/// intentionally independent - one is "protocol said its payload
/// shape ticked", the other is "the trait crate said its outer
/// cursor shape ticked" - and they tick on different events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpaqueChangeState {
    pub protocol: ProtocolKind,
    pub envelope_version: PayloadVersion,
    pub bytes: Vec<u8>,
}

/// Why persisted cursor state cannot be resumed. The classification belongs
/// here so every provider gives the engine the same recovery instruction.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CursorDecodeFault {
    ProtocolMismatch,
    FutureVersion,
    /// Older than the current layout across a bump that invalidated more than
    /// this scope: see [`PayloadBump::ResetAccount`].
    RetiredVersion,
    /// Older than the current layout, but every bump since left other scopes'
    /// state valid: see [`PayloadBump::ResetScope`].
    RetiredScope {
        scope: CursorScope,
    },
    Malformed,
    ScopeMismatch {
        scope: CursorScope,
    },
    /// Token belongs to another account; no stored scope can safely consume it.
    IdentityMismatch,
}

impl CursorDecodeFault {
    /// The only scope that needs restarting, or `None` for an account reset.
    #[must_use]
    pub fn restart_scope(&self) -> Option<&CursorScope> {
        match self {
            Self::ScopeMismatch { scope } | Self::RetiredScope { scope } => Some(scope),
            Self::ProtocolMismatch
            | Self::FutureVersion
            | Self::RetiredVersion
            | Self::Malformed
            | Self::IdentityMismatch => None,
        }
    }

    /// Build the shared classification. The scoped faults carry their own
    /// cursor; callers decorate other faults with diagnostic scope and detail.
    pub fn builder(
        &self,
        protocol: crate::Protocol,
        operation: crate::AccountOperation,
    ) -> crate::AccountErrorBuilder {
        // An enterprise user expects unreadable durable state to be rebuilt,
        // including dependent backfill state, rather than blamed on the server.
        // A readable token filed under another scope needs only that scope
        // reset, and so does a layout its provider declared scope-local: a user
        // should not wait for a whole account because one folder's saved
        // position changed shape.
        let cause = match self.restart_scope() {
            Some(scope) => crate::StateCause::CursorInvalid {
                scope: scope.clone(),
            },
            None => crate::StateCause::SchemaIncompatible,
        };
        crate::AccountErrorBuilder::new(crate::PrimaryCause::State(cause))
            .protocol(protocol)
            .operation(operation)
    }
}

/// The payload-owned halves of a stored cursor. `advanced_through` has no
/// version of its own: the payload version covers both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadParts {
    pub bytes: Vec<u8>,
    pub advanced_through: Option<OpaqueProgressBytes>,
}

/// Rewrites a payload from one version to the next. Pure: every read of the
/// stored cursor repeats it until a checkpoint is written at the current
/// version. `None` means the input is unreadable under the version it declares.
pub type PayloadMigration = fn(&CursorScope, PayloadParts) -> Option<PayloadParts>;

/// What one payload version bump did to state stored under the version before it.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum PayloadBump {
    /// Only the layout changed, and the old bytes hold everything the new
    /// layout needs.
    Migrate(PayloadMigration),
    /// The position cannot be carried over, but every object id and every
    /// other scope's state is still valid. Dependent backfill rows survive.
    ResetScope,
    /// Ids or other state shared beyond this scope changed meaning, so the
    /// consumer's stored ids must be minted again.
    ResetAccount,
}

/// Classifies the bump from the given version to the next one, for a cursor
/// of the given scope. Must be deterministic. Answer
/// [`PayloadBump::ResetAccount`] for every version not listed.
pub type PayloadHistory = fn(PayloadVersion, &CursorScope) -> PayloadBump;

/// A provider's payload layout: the version it writes, and what each earlier
/// version means. Every decode door of a provider opens through one schema, so
/// no two of them can disagree about a retired cursor.
#[derive(Debug, Clone, Copy)]
pub struct PayloadSchema {
    protocol: ProtocolKind,
    current: PayloadVersion,
    history: PayloadHistory,
}

/// A payload at the current version, borrowed unless it was migrated. It is a
/// view: the stored cursor keeps its own bytes and version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadView<'a> {
    pub bytes: Cow<'a, [u8]>,
    pub advanced_through: Option<Cow<'a, OpaqueProgressBytes>>,
}

impl PayloadSchema {
    /// A schema under which every retired version resets the account.
    #[must_use]
    pub const fn new(protocol: ProtocolKind, current: PayloadVersion) -> Self {
        Self {
            protocol,
            current,
            history: |_, _| PayloadBump::ResetAccount,
        }
    }

    /// Declare what the bumps before the current version meant.
    #[must_use]
    pub const fn with_history(mut self, history: PayloadHistory) -> Self {
        self.history = history;
        self
    }

    /// Open a stored cursor at the current version.
    pub fn open<'a>(&self, cursor: &'a ChangeCursor) -> Result<PayloadView<'a>, CursorDecodeFault> {
        self.open_state(
            &cursor.scope,
            &cursor.server_state,
            cursor.advanced_through.as_ref(),
        )
    }

    /// [`Self::open`] for a caller holding the cursor's parts.
    ///
    /// The whole span of bumps is judged before any migration runs: one
    /// account reset outranks every scope reset, and either outranks a
    /// migration. A layout-only bump therefore never hides the id change that
    /// followed it. A migration that cannot read its input is `Malformed`,
    /// since unreadable bytes say nothing about which other state they affect.
    pub fn open_state<'a>(
        &self,
        scope: &CursorScope,
        state: &'a OpaqueChangeState,
        advanced_through: Option<&'a OpaqueProgressBytes>,
    ) -> Result<PayloadView<'a>, CursorDecodeFault> {
        if state.protocol != self.protocol {
            return Err(CursorDecodeFault::ProtocolMismatch);
        }
        if state.envelope_version > self.current {
            return Err(CursorDecodeFault::FutureVersion);
        }
        if state.envelope_version == self.current {
            return Ok(PayloadView {
                bytes: Cow::Borrowed(&state.bytes),
                advanced_through: advanced_through.map(Cow::Borrowed),
            });
        }
        let bumps = || {
            (state.envelope_version.get()..self.current.get())
                .map(|from| (self.history)(PayloadVersion::new(from), scope))
        };
        let mut reset_scope = false;
        for bump in bumps() {
            match bump {
                PayloadBump::ResetAccount => return Err(CursorDecodeFault::RetiredVersion),
                PayloadBump::ResetScope => reset_scope = true,
                PayloadBump::Migrate(_) => {}
            }
        }
        if reset_scope {
            return Err(CursorDecodeFault::RetiredScope {
                scope: scope.clone(),
            });
        }
        let mut parts = PayloadParts {
            bytes: state.bytes.clone(),
            advanced_through: advanced_through.cloned(),
        };
        for bump in bumps() {
            if let PayloadBump::Migrate(migrate) = bump {
                parts = migrate(scope, parts).ok_or(CursorDecodeFault::Malformed)?;
            }
        }
        Ok(PayloadView {
            bytes: Cow::Owned(parts.bytes),
            advanced_through: parts.advanced_through.map(Cow::Owned),
        })
    }
}

/// Mid-page resumption marker, opaque bytes owned by the protocol crate.
/// `None` when the protocol's pagination has no mid-page resume point
/// (Gmail history pages, Graph delta pages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpaqueProgressBytes(pub Vec<u8>);

/// Cursor handed back to the protocol crate on resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeCursor {
    pub scope: CursorScope,
    pub server_state: OpaqueChangeState,
    pub advanced_through: Option<OpaqueProgressBytes>,
    pub envelope_version: TraitEnvelopeVersion,
}

impl ChangeCursor {
    /// Validate the trait-owned outer envelope before protocol dispatch.
    pub fn validate_envelope(&self) -> Result<(), ChangeCursorEnvelopeMismatch> {
        if self.envelope_version.get() == CHANGE_CURSOR_ENVELOPE_VERSION {
            Ok(())
        } else {
            Err(ChangeCursorEnvelopeMismatch {
                expected: CHANGE_CURSOR_ENVELOPE_VERSION,
                found: self.envelope_version.get(),
            })
        }
    }
}

/// Result of `Account::establish_initial_cursor(scope)`.
///
/// - `Ready(cursor)`: the protocol minted a cursor cheaply (one
///   round-trip or factory-cached). The engine starts
///   `changes_stream(cursor)` immediately and runs `inventory_stream`
///   in parallel as backfill.
/// - `EstablishViaInventory`: the protocol has no cheap-mint
///   primitive. The engine must call `inventory_stream(scope)` first;
///   its terminal `Done` event carries the established cursor in its
///   checkpoint.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum CursorEstablishment {
    Ready(ChangeCursor),
    EstablishViaInventory,
}

/// Scope lifecycle event surfaced from `Account::scope_lifecycle_stream`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ScopeLifecycle {
    Created(MembershipScope),
    Renamed {
        old: MembershipScope,
        new: MembershipScope,
        old_name: String,
        new_name: String,
    },
    Deleted(MembershipScope),
}

/// Ongoing lifecycle changes and successful-poll heartbeats. The provider
/// owns successful poll cadence. On the first failure it yields `Terminated`
/// and ends without retrying; the engine owns reconnect, throttle holds,
/// backoff and directive routing. Only `Polled` or `Lifecycle` demonstrates
/// health and resets the engine's consecutive-failure count. Replacement of
/// the account carries that count forward.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ScopeLifecycleEvent {
    /// A complete successful poll, including pagination, follow-up reads and
    /// the state commit. Never emitted after a partially failed poll.
    Polled,
    Lifecycle(ScopeLifecycle),
    Terminated(crate::error::AccountError),
}

/// Engine-facing introspection over an opaque cursor.
///
/// Account-aware (not pure-cursor) because cost depends on capability
/// state, not the cursor in isolation: a fresh JMAP `State` is `Cheap`;
/// a Gmail `historyId` that will fall back to full resync is `Expensive`.
#[derive(Debug, Clone)]
pub struct CursorDescriptor {
    pub cost_class: CostClass,
    pub strategy: SyncStrategy,
    pub freshness: Option<std::time::Instant>,
}

/// Coarse cost class used by the engine to schedule work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CostClass {
    Cheap,
    Medium,
    Expensive,
}

/// Resolved strategy a cursor will use to fetch its next batch.
///
/// IMAP picks one of `QResync`/`Condstore`/`Basic`; JMAP and Gmail
/// surface `ServerCursor` (their cursors are always server-issued);
/// Graph delta is `ServerCursor`; `Poll` is a client-maintained
/// watermark poll with no server-issued cursor (Graph public folders);
/// `None` means a cursor type that does not advance (used in tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyncStrategy {
    QResync,
    Condstore,
    Basic,
    ServerCursor,
    Poll,
    None,
}

impl ObjectType {
    /// Stable tag in the sync cursor envelope. Append new tags; never renumber.
    /// Tag 3 is retired: historical Event scopes decode as CalendarEvent (tag 6).
    #[must_use]
    pub const fn cursor_tag(self) -> u8 {
        match self {
            Self::Email => 0,
            Self::Mailbox => 1,
            Self::Thread => 2,
            Self::Contact => 4,
            Self::EmailSubmission => 5,
            Self::CalendarEvent => 6,
            Self::ContactGroup => 7,
        }
    }
}

impl ProtocolKind {
    /// Stable tag in the sync cursor envelope. Append new tags; never renumber.
    #[must_use]
    pub const fn cursor_tag(self) -> u8 {
        match self {
            Self::Jmap => 0,
            Self::Imap => 1,
            Self::Gmail => 2,
            Self::CardDav => 4,
            Self::CalDav => 5,
            Self::Graph => 3,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_protocols_keep_their_error_identity() {
        for (cursor_protocol, error_protocol) in [
            (ProtocolKind::Jmap, crate::Protocol::Jmap),
            (ProtocolKind::Imap, crate::Protocol::Imap),
            (ProtocolKind::Gmail, crate::Protocol::Gmail),
            (ProtocolKind::CardDav, crate::Protocol::CardDav),
            (ProtocolKind::CalDav, crate::Protocol::CalDav),
            (ProtocolKind::Graph, crate::Protocol::Graph),
        ] {
            assert_eq!(crate::Protocol::from(cursor_protocol), error_protocol);
        }
    }

    #[test]
    fn persisted_cursor_faults_have_one_recovery_policy() {
        use crate::{AccountOperation, EngineDirective, ErrorScope, Protocol, RecoveryClass};
        for fault in [
            CursorDecodeFault::ProtocolMismatch,
            CursorDecodeFault::FutureVersion,
            CursorDecodeFault::RetiredVersion,
            CursorDecodeFault::RetiredScope {
                scope: CursorScope::Account,
            },
            CursorDecodeFault::Malformed,
            CursorDecodeFault::ScopeMismatch {
                scope: CursorScope::Account,
            },
            CursorDecodeFault::IdentityMismatch,
        ] {
            let error = fault
                .builder(Protocol::Imap, AccountOperation::SyncChanges)
                .scope(ErrorScope::Cursor(CursorScope::Account))
                .try_build()
                .expect("valid cursor classification");
            let expected = if matches!(
                fault,
                CursorDecodeFault::ScopeMismatch { .. } | CursorDecodeFault::RetiredScope { .. }
            ) {
                EngineDirective::RestartScope(CursorScope::Account)
            } else {
                EngineDirective::SchemaIncompatible
            };
            assert_eq!(error.recovery(), &RecoveryClass::Engine(expected));
        }
    }

    fn payload_cursor(scope: CursorScope, version: u32, bytes: &[u8]) -> ChangeCursor {
        ChangeCursor {
            scope,
            server_state: OpaqueChangeState {
                protocol: ProtocolKind::Imap,
                envelope_version: PayloadVersion::new(version),
                bytes: bytes.to_vec(),
            },
            advanced_through: Some(OpaqueProgressBytes(bytes.to_vec())),
            envelope_version: TraitEnvelopeVersion::new(CHANGE_CURSOR_ENVELOPE_VERSION),
        }
    }

    #[test]
    fn a_schema_checks_protocol_before_version_and_retires_to_account_by_default() {
        let cursor = payload_cursor(CursorScope::Account, 2, &[7]);
        let schema = |protocol, version| PayloadSchema::new(protocol, PayloadVersion::new(version));
        let current = schema(ProtocolKind::Imap, 2);
        let view = current.open(&cursor).expect("current version");
        assert!(matches!(view.bytes, Cow::Borrowed([7])));
        assert_eq!(
            view.advanced_through.as_deref(),
            cursor.advanced_through.as_ref()
        );
        for (schema, fault) in [
            (
                schema(ProtocolKind::Graph, 1),
                CursorDecodeFault::ProtocolMismatch,
            ),
            (
                schema(ProtocolKind::Imap, 1),
                CursorDecodeFault::FutureVersion,
            ),
            (
                schema(ProtocolKind::Imap, 3),
                CursorDecodeFault::RetiredVersion,
            ),
        ] {
            assert_eq!(schema.open(&cursor), Err(fault));
        }
    }

    /// Bumps of the test schema, by the version they leave: 1 changed ids, 2
    /// invalidated calendar positions only, 3 and 4 changed layout alone.
    fn test_history(from: PayloadVersion, scope: &CursorScope) -> PayloadBump {
        fn append(parts: PayloadParts, tag: u8) -> PayloadParts {
            let mut parts = parts;
            parts.bytes.push(tag);
            if let Some(progress) = &mut parts.advanced_through {
                progress.0.push(tag);
            }
            parts
        }
        match from.get() {
            2 if matches!(scope, CursorScope::Type(ObjectType::CalendarEvent)) => {
                PayloadBump::ResetScope
            }
            2 => PayloadBump::Migrate(|_, parts| Some(parts)),
            3 => {
                PayloadBump::Migrate(|_, parts| (!parts.bytes.is_empty()).then(|| append(parts, 4)))
            }
            4 => PayloadBump::Migrate(|_, parts| Some(append(parts, 5))),
            _ => PayloadBump::ResetAccount,
        }
    }

    #[test]
    fn a_retired_payload_takes_the_strongest_meaning_of_the_bumps_it_crossed() {
        let schema = PayloadSchema::new(ProtocolKind::Imap, PayloadVersion::new(5))
            .with_history(test_history);
        let mail = CursorScope::Type(ObjectType::Email);
        let calendar = CursorScope::Type(ObjectType::CalendarEvent);

        // Layout-only bumps run in order over both halves, and leave the
        // stored cursor alone.
        let stored = payload_cursor(mail.clone(), 2, &[9]);
        let before = stored.clone();
        let view = schema.open(&stored).expect("migrated");
        assert_eq!(&*view.bytes, &[9, 4, 5]);
        assert_eq!(
            view.advanced_through.as_deref(),
            Some(&OpaqueProgressBytes(vec![9, 4, 5]))
        );
        assert_eq!(stored, before);

        // A scope reset outranks the migrations after it, for its scope only.
        assert_eq!(
            schema.open(&payload_cursor(calendar.clone(), 2, &[9])),
            Err(CursorDecodeFault::RetiredScope {
                scope: calendar.clone()
            })
        );
        assert!(schema.open(&payload_cursor(calendar, 3, &[9])).is_ok());

        // An id change is never hidden by the milder bumps after it, and an
        // unlisted version resets the account.
        for version in [0, 1] {
            assert_eq!(
                schema.open(&payload_cursor(mail.clone(), version, &[9])),
                Err(CursorDecodeFault::RetiredVersion)
            );
        }
        // Nor does an account reset lose to a scope reset it follows.
        let later_ids = PayloadSchema::new(ProtocolKind::Imap, PayloadVersion::new(3))
            .with_history(|from, _| match from.get() {
                1 => PayloadBump::ResetScope,
                _ => PayloadBump::ResetAccount,
            });
        assert_eq!(
            later_ids.open(&payload_cursor(mail.clone(), 1, &[9])),
            Err(CursorDecodeFault::RetiredVersion)
        );

        assert_eq!(
            schema.open(&payload_cursor(mail, 3, &[])),
            Err(CursorDecodeFault::Malformed)
        );
    }

    #[test]
    fn outer_cursor_envelope_validation_rejects_any_other_version() {
        let cursor = ChangeCursor {
            scope: CursorScope::Account,
            server_state: OpaqueChangeState {
                protocol: ProtocolKind::Gmail,
                envelope_version: crate::cursor::PayloadVersion::new(9),
                bytes: Vec::new(),
            },
            advanced_through: None,
            envelope_version: crate::cursor::TraitEnvelopeVersion::new(
                CHANGE_CURSOR_ENVELOPE_VERSION + 1,
            ),
        };
        let mismatch = cursor
            .validate_envelope()
            .expect_err("version must be gated");
        assert_eq!(mismatch.expected, CHANGE_CURSOR_ENVELOPE_VERSION);
        assert_eq!(mismatch.found, CHANGE_CURSOR_ENVELOPE_VERSION + 1);
    }
}
