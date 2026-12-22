use serde::Serialize;

use crate::calendar::{CalendarId, EventId};
use crate::contact::ContactId;
use crate::cursor::{CursorScope, ObjectType};
use crate::ids::{MailboxId, ObjectId, PrincipalId, ThreadId};

#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ErrorScope {
    Submission {
        id: ObjectId,
    },
    CloudFile {
        id: String,
    },
    UploadSession,
    Account,
    /// An IMAP namespace prefix, not a selectable mailbox.
    Namespace {
        prefix: String,
    },
    Cursor(CursorScope),
    /// A principal whose shared account surface failed.
    Owner {
        id: PrincipalId,
    },
    /// A native mail container, distinct from its owning principal.
    Mailbox {
        id: MailboxId,
    },
    Message {
        id: ObjectId,
    },
    Thread {
        id: ThreadId,
    },
    Calendar {
        id: CalendarId,
    },
    Event {
        id: EventId,
    },
    CalendarCollection,
    Contact {
        id: ContactId,
    },
    ContactCollection,
    /// A provider-native server filter or script.
    Filter {
        id: crate::ServerFilterId,
    },
    /// A read-only directory gateway, identified by its resolved URL.
    DirectoryGateway {
        url: String,
    },
    /// One envelope recipient of a submission, by mailbox address as the
    /// caller supplied it. Names a delivery target, not an account object.
    Recipient {
        address: String,
    },
}

impl ErrorScope {
    /// The individual resource identified by this scope, when its kind is known.
    ///
    /// Collection scopes report the kind they collect (`Calendar`, `Contact`)
    /// with no object id, so a collection-scoped miss is still a typed
    /// not-found. Cursor scopes identify sync state rather than the object
    /// that a request missed. Scopes without a corresponding resource kind
    /// return `None`.
    pub fn resource(&self) -> Option<super::ResourceKind> {
        use super::ResourceKind;
        match self {
            Self::Message { .. } => Some(ResourceKind::Message),
            Self::Mailbox { .. } => Some(ResourceKind::Mailbox),
            Self::Thread { .. } => Some(ResourceKind::Thread),
            Self::Calendar { .. } | Self::CalendarCollection => Some(ResourceKind::Calendar),
            Self::Event { .. } => Some(ResourceKind::Event),
            Self::Contact { .. } | Self::ContactCollection => Some(ResourceKind::Contact),
            Self::Filter { .. } => Some(ResourceKind::Filter),
            Self::Owner { .. }
            | Self::Submission { .. }
            | Self::CloudFile { .. }
            | Self::UploadSession
            | Self::Account
            | Self::Namespace { .. }
            | Self::Cursor(_)
            | Self::DirectoryGateway { .. }
            | Self::Recipient { .. } => None,
        }
    }

    /// The object id carried by this scope, without allocating.
    ///
    /// Cursor ids name sync state, and gateway URLs name endpoints, so neither
    /// is an object id. An id can be present without a known resource kind.
    pub fn object_id(&self) -> Option<&str> {
        match self {
            Self::Submission { id } => Some(&id.0),
            Self::CloudFile { id } => Some(id),
            Self::Mailbox { id } => Some(&id.0),
            Self::Owner { id } => Some(&id.0),
            Self::Message { id } => Some(&id.0),
            Self::Thread { id } => Some(&id.0),
            Self::Calendar { id } => Some(&id.0),
            Self::Event { id } => Some(&id.0),
            Self::Contact { id } => Some(&id.0),
            Self::Filter { id } => Some(&id.0),
            Self::UploadSession
            | Self::Account
            | Self::Namespace { .. }
            | Self::Cursor(_)
            | Self::CalendarCollection
            | Self::ContactCollection
            | Self::DirectoryGateway { .. }
            | Self::Recipient { .. } => None,
        }
    }
}

/// One serialized `(name, value)` pair. Every `ErrorScope` field is a
/// string, so the whole projection fits a flat array.
type ScopeField<'a> = (&'static str, &'a str);

/// Fixed-capacity accumulator for the serialized projection. Four is
/// the widest shape (`Cursor(FolderType)`: kind + scope_kind +
/// folder_id + object_type).
struct ScopeFields<'a> {
    buf: [ScopeField<'a>; 4],
    len: usize,
}

impl<'a> ScopeFields<'a> {
    fn new() -> Self {
        Self {
            buf: [("", ""); 4],
            len: 0,
        }
    }

    fn push(mut self, name: &'static str, value: &'a str) -> Self {
        self.buf[self.len] = (name, value);
        self.len += 1;
        self
    }

    fn as_slice(&self) -> &[ScopeField<'a>] {
        &self.buf[..self.len]
    }
}

/// The serialized projection of an `ErrorScope`, names and values
/// together. `serialize` declares `len()` as the struct field count and
/// then writes exactly these pairs, so the declared count cannot drift
/// from the fields actually written. A mismatch corrupts output in
/// length-prefixed formats (bincode, postcard, compact MessagePack),
/// which self-describing JSON would have hidden.
fn scope_fields(scope: &ErrorScope) -> ScopeFields<'_> {
    let fields = ScopeFields::new();
    match scope {
        ErrorScope::Submission { id } => fields.push("kind", "submission").push("id", &id.0),
        ErrorScope::CloudFile { id } => fields.push("kind", "cloud_file").push("id", id),
        ErrorScope::UploadSession => fields.push("kind", "upload_session"),
        ErrorScope::Account => fields.push("kind", "account"),
        ErrorScope::Namespace { prefix } => fields.push("kind", "namespace").push("prefix", prefix),
        ErrorScope::Cursor(cursor) => cursor_scope_fields(fields.push("kind", "cursor"), cursor),
        ErrorScope::Owner { id } => fields.push("kind", "owner").push("id", &id.0),
        ErrorScope::Mailbox { id } => fields.push("kind", "mailbox").push("id", &id.0),
        ErrorScope::Message { id } => fields.push("kind", "message").push("id", &id.0),
        ErrorScope::Thread { id } => fields.push("kind", "thread").push("id", &id.0),
        ErrorScope::Calendar { id } => fields.push("kind", "calendar").push("id", &id.0),
        ErrorScope::Event { id } => fields.push("kind", "event").push("id", &id.0),
        ErrorScope::CalendarCollection => fields.push("kind", "calendar_collection"),
        ErrorScope::Contact { id } => fields.push("kind", "contact").push("id", &id.0),
        ErrorScope::Filter { id } => fields.push("kind", "filter").push("id", &id.0),
        ErrorScope::ContactCollection => fields.push("kind", "contact_collection"),
        ErrorScope::DirectoryGateway { url } => {
            fields.push("kind", "directory_gateway").push("url", url)
        }
        ErrorScope::Recipient { address } => {
            fields.push("kind", "recipient").push("address", address)
        }
    }
}

fn cursor_scope_fields<'a>(fields: ScopeFields<'a>, scope: &'a CursorScope) -> ScopeFields<'a> {
    match scope {
        CursorScope::Account => fields.push("scope_kind", "account"),
        CursorScope::Type(ty) => fields
            .push("scope_kind", "type")
            .push("object_type", object_type_name(*ty)),
        CursorScope::Query(id) => fields.push("scope_kind", "query").push("query_id", &id.0),
        CursorScope::Folder(id) => fields.push("scope_kind", "folder").push("folder_id", &id.0),
        CursorScope::FolderType { folder, ty } => fields
            .push("scope_kind", "folder_type")
            .push("folder_id", &folder.0)
            .push("object_type", object_type_name(*ty)),
    }
}

impl Serialize for ErrorScope {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;

        let fields = scope_fields(self);
        let fields = fields.as_slice();
        let mut state = serializer.serialize_struct("ErrorScope", fields.len())?;
        for (name, value) in fields {
            state.serialize_field(name, value)?;
        }
        state.end()
    }
}

fn object_type_name(ty: ObjectType) -> &'static str {
    match ty {
        ObjectType::Email => "email",
        ObjectType::Mailbox => "mailbox",
        ObjectType::Thread => "thread",
        ObjectType::Contact => "contact",
        ObjectType::EmailSubmission => "email_submission",
        ObjectType::CalendarEvent => "calendar_event",
        ObjectType::ContactGroup => "contact_group",
    }
}

enum Replay {
    Idempotent,
    CheckTarget,
    CheckAndDedupe,
}

enum AbsentTarget {
    Report,
    Skip,
}

// Define each operation together with its durable tag and recovery policy.
// Keep declaration order stable for serializers and append new tags.
macro_rules! account_operations {
    ($( $(#[$attr:meta])* $name:ident = $tag:literal, $replay:ident, $absent:ident, )+) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
        #[non_exhaustive]
        #[repr(u8)]
        pub enum AccountOperation {
            $( $(#[$attr])* $name = $tag, )+
        }

        impl AccountOperation {
            /// All operations known to this version, in declaration order.
            pub const KNOWN: &'static [Self] = &[$(Self::$name),+];

            const fn replay(self) -> Replay {
                match self {
                    $( Self::$name => Replay::$replay, )+
                }
            }

            const fn absent_target(self) -> AbsentTarget {
                match self {
                    $( Self::$name => AbsentTarget::$absent, )+
                }
            }

            pub(crate) const fn from_ledger_tag(tag: u8) -> Option<Self> {
                match tag {
                    $( $tag => Some(Self::$name), )+
                    _ => None,
                }
            }
        }
    };
}

account_operations! {
    // Operation               Tag  Replay           Absent target
    CategoryDefinitionsList  =  0, Idempotent,      Report,
    MessageReactionsRead     =  1, Idempotent,      Report,
    Discover                 =  2, Idempotent,      Report,
    EstablishCursor          =  3, Idempotent,      Report,
    DiscoverCursorScopes     =  4, Idempotent,      Report,
    DiscoverMemberships      =  5, Idempotent,      Report,
    ScopeLifecycle           =  6, Idempotent,      Report,
    SyncInventory            =  7, Idempotent,      Report,
    SyncChanges              =  8, Idempotent,      Report,
    Hydrate                  =  9, Idempotent,      Report,
    HydrateThread            = 10, Idempotent,      Report,
    HydrateMessage           = 11, Idempotent,      Report,
    OpenBlob                 = 12, Idempotent,      Report,
    OpenBlobRange            = 13, Idempotent,      Report,
    OpenRawRfc822            = 14, Idempotent,      Report,
    PushSubscribe            = 15, CheckAndDedupe,  Report,
    PushUnsubscribe          = 16, Idempotent,      Report,
    PushStream               = 17, Idempotent,      Report,
    UpdateFlags              = 18, Idempotent,      Skip,
    SetStarred               = 19, Idempotent,      Skip,
    MarkReplied              = 20, Idempotent,      Skip,
    MarkForwarded            = 21, Idempotent,      Skip,
    MarkMdnSent              = 22, Idempotent,      Skip,
    BulkMove                 = 23, CheckTarget,     Skip,
    BulkDestroy              = 24, CheckTarget,     Skip,
    MoveThread               = 25, CheckTarget,     Skip,
    DeleteThread             = 26, CheckTarget,     Skip,
    AddToContainer           = 27, CheckTarget,     Skip,
    RemoveFromContainer      = 28, CheckTarget,     Skip,
    SetKeyword               = 29, Idempotent,      Skip,
    SetLabelMembership       = 30, Idempotent,      Skip,
    SetCategory              = 31, Idempotent,      Skip,
    SetExtendedProperty      = 32, Idempotent,      Skip,
    SetImportance            = 33, Idempotent,      Skip,
    SetIsRead                = 34, Idempotent,      Skip,
    Send                     = 35, CheckAndDedupe,  Report,
    AttachmentUpload         = 36, CheckAndDedupe,  Report,
    HostAttachment           = 37, CheckAndDedupe,  Report,
    DraftCreate              = 38, CheckAndDedupe,  Report,
    DraftUpdate              = 39, Idempotent,      Report,
    DraftDiscard             = 40, CheckTarget,     Skip,
    DraftSend                = 41, CheckAndDedupe,  Report,
    CancelScheduledSend      = 42, CheckTarget,     Report,
    RescheduleSend           = 43, CheckAndDedupe,  Report,
    Search                   = 44, Idempotent,      Report,
    SearchMessages           = 45, Idempotent,      Report,
    ContainersList           = 46, Idempotent,      Report,
    ContainerCreate          = 47, CheckAndDedupe,  Report,
    ContainerRename          = 48, CheckTarget,     Report,
    ContainerMove            = 49, CheckTarget,     Report,
    ContainerDelete          = 50, CheckTarget,     Report,
    IdentitiesList           = 51, Idempotent,      Report,
    IdentityUpdate           = 52, Idempotent,      Report,
    VacationGet              = 53, Idempotent,      Report,
    VacationSet              = 54, Idempotent,      Report,
    QuotaGet                 = 55, Idempotent,      Report,
    FiltersList              = 56, Idempotent,      Report,
    FilterCreate             = 57, CheckAndDedupe,  Report,
    FilterUpdate             = 58, CheckAndDedupe,  Report,
    FilterDelete             = 59, CheckTarget,     Report,
    FilterValidate           = 60, Idempotent,      Report,
    AddressBooksList         = 61, Idempotent,      Report,
    ContactsList             = 62, Idempotent,      Report,
    ContactGet               = 63, Idempotent,      Report,
    ContactCreate            = 64, CheckAndDedupe,  Report,
    ContactUpdate            = 65, Idempotent,      Report,
    ContactDelete            = 66, CheckTarget,     Report,
    ContactSearch            = 67, Idempotent,      Report,
    ContactAutocomplete      = 68, Idempotent,      Report,
    DirectorySearch          = 69, Idempotent,      Report,
    DirectoryGroupsList      = 70, Idempotent,      Report,
    DirectoryGroupExpand     = 71, Idempotent,      Report,
    CalendarsList            = 72, Idempotent,      Report,
    EventsInRange            = 73, Idempotent,      Report,
    EventGet                 = 74, Idempotent,      Report,
    EventCreate              = 75, CheckAndDedupe,  Report,
    EventUpdate              = 76, Idempotent,      Report,
    EventDelete              = 77, CheckTarget,     Report,
    EventRsvp                = 78, CheckAndDedupe,  Report,
    EventSearch              = 79, Idempotent,      Report,
    EventAutocomplete        = 80, Idempotent,      Report,
    Close                    = 81, Idempotent,      Report,
    Expunge                  = 82, CheckTarget,     Report,
    /// `Account::scheduled_sends_list`.
    ScheduledSendsList       = 83, Idempotent,      Report,
}

impl AccountOperation {
    /// Stable tag in the sync ledger error digest.
    #[must_use]
    pub const fn ledger_tag(self) -> u8 {
        self as u8
    }

    /// Whether a confirmed absent mutation subject is `MutationSuccess::Skipped`.
    ///
    /// Outlook users expect vanished mail to leave the view when moving,
    /// deleting or editing its presentation, without an error or a claim that
    /// this call applied the edit. Discarding an absent draft is likewise done.
    /// Reads, sends, scheduling changes and non-mail edits retain NotFound:
    /// absence cannot supply content, deliver mail or confirm the requested edit.
    /// This applies to the subject only, never a missing destination or blob.
    #[must_use]
    pub const fn skips_absent_target(self) -> bool {
        matches!(self.absent_target(), AbsentTarget::Skip)
    }

    /// Whether a `Protocol(PartialResponse)` on this operation adds
    /// `ReconcileAction::DedupeByClientId` to its reconcile advice. Scoped to
    /// that one derivation; an override never changes it.
    ///
    /// The destroy family (destroys, discards, cancellations, expunges) is
    /// `false`: removing an object creates nothing a client id could find
    /// twice. An enterprise user whose delete got no answer expects the
    /// client to check whether the item is still there and delete it again,
    /// not to be told to hunt for duplicates - and the engine protects any
    /// target carrying dedupe advice from reassertion, which left Graph's
    /// and JMAP's usual ambiguous destroy answer never re-issued. The
    /// remaining `CheckTarget` means verify the ORIGINAL target: its ids,
    /// validator or epoch. A same-named replacement (IMAP mailbox, Sieve
    /// script, DAV URL) or a re-resolved thread membership is not that
    /// target, and an absent scheduled-send handle is not proof the send was
    /// cancelled (it may have gone out).
    ///
    /// The relocation family (`BulkMove`, `MoveThread`, `AddToContainer`,
    /// `RemoveFromContainer`, `ContainerRename`, `ContainerMove`) is `false`
    /// too: a move, label edit or rename carries no client id, so dedupe by
    /// client id is advice nobody can act on. Every flat `PartialResponse`
    /// producer for these addresses an existing object by id (Graph and EWS
    /// move, JMAP `mailboxIds` and Mailbox updates, Gmail label modify). EWS
    /// move does create a replacement item, but nothing correlates it by
    /// client id; whether it landed is a destination read-back, which
    /// `CheckTarget` already asks for. IMAP's COPY-based move fallback, the
    /// one path that can leave a second copy, reports through a partial-commit
    /// record (`Copied`, `Blocking`) whose replay protection never consults
    /// this table. An Outlook user whose move got no answer expects the
    /// message shown where it actually is, not a duplicate hunt; and a
    /// same-submission item the server explicitly declined stays eligible for
    /// its own retry instead of being swept into protected read-back.
    ///
    /// Every other non-idempotent operation keeps dedupe advice: creates,
    /// sends, uploads and subscriptions can leave a second object a client
    /// id finds. Idempotent operations never reach this question.
    #[must_use]
    pub const fn reconcile_dedupes_by_client_id(self) -> bool {
        matches!(self.replay(), Replay::CheckAndDedupe)
    }

    #[must_use]
    pub fn is_idempotent(self) -> bool {
        // The non-idempotent set is every operation whose blind same-request
        // retry could double-apply a side effect: sends, creates, moves,
        // destroys/expunges/discards, attachment uploads, and the draft /
        // destructive container/contact/event/filter operations and other
        // non-repeatable writers. For these, an in-flight transport drop must
        // route to `Reconcile` (probe the target), not a blind
        // `Retry(SameRequest)`.
        //
        // Destroy/expunge/discard are non-idempotent here even though a
        // re-delete of an already-gone object reaches the same end state:
        // an in-flight drop has no proof the destroy reached the server,
        // and the reconcile lane is the correct uniform "did my mutation
        // land?" handling. Moves are non-idempotent for the same reason
        // (the source may already be gone).
        //
        // `ContainerRename` looks like an absolute-state write but is NOT one
        // on every protocol: IMAP `RENAME old new` is keyed on the OLD NAME,
        // not on a stable id, so a blind replay after an in-flight drop that
        // actually landed addresses a mailbox that no longer exists and
        // reports a spurious permanent failure for an operation that
        // succeeded. JMAP/Gmail/Graph rename by id and would be safe, but this
        // table has no provider dimension, so it takes the conservative
        // branch; a provider that renames by id can widen its own case with
        // `idempotency_override(true)`.
        //
        // Reads, discovery and absolute-state writes against known ids are
        // repeatable. Reapplying flag edits, id-keyed updates and singleton
        // settings drives the target to the same value.
        // FilterUpdate is an exception: Gmail implements it as delete+create,
        // and ManageSieve keys on script name, so replay can double-apply.
        matches!(self.replay(), Replay::Idempotent)
    }
}

/// Vendor or vendor API identity, including provider expression languages.
/// This is independent of the transport or cursor protocol an account uses.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize)]
#[non_exhaustive]
pub enum Provider {
    /// The account vendor for the non-mail Google APIs (Calendar, People,
    /// Drive). Gmail stays the provider for Google mail and for server-side
    /// filters, including `FilterCondition::ProviderExpression`.
    Google,
    Fastmail,
    /// Google mail, and the provider a Gmail filter expression must name.
    Gmail,
    Microsoft,
    Icloud,
    Yahoo,
    Custom,
}

/// Protocol of the failing API or transport leg. A composed account can report
/// several protocols even though `Account::protocol()` names one primary.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize)]
#[non_exhaustive]
pub enum Protocol {
    GoogleCalendar,
    GooglePeople,
    GoogleDrive,
    Jmap,
    Imap,
    CardDav,
    Smtp,
    Lmtp,
    Gmail,
    Graph,
    Ews,
    CalDav,
    /// RFC 5804 ManageSieve, the server-side filter leg an IMAP account may
    /// compose. Kept distinct from `Imap` so a filter failure is never
    /// attributed to the mail session.
    ManageSieve,
    /// The protocol is not derivable at the point the error was classified.
    ///
    /// Used for engine errors and provider-neutral helpers. Protocol crates
    /// know their own protocol and must stamp it when propagating a shared
    /// helper's refusal.
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::{AccountOperation, ErrorScope, scope_fields};
    use crate::cursor::{CursorScope, ObjectType};
    use crate::ids::{FolderId, QueryId};

    #[test]
    fn resource_and_object_id_cover_every_scope_shape() {
        use crate::error::ResourceKind;

        let cases = [
            (
                ErrorScope::Message { id: "m".into() },
                Some(ResourceKind::Message),
                Some("m"),
            ),
            (
                ErrorScope::Mailbox { id: "b".into() },
                Some(ResourceKind::Mailbox),
                Some("b"),
            ),
            (
                ErrorScope::Thread { id: "t".into() },
                Some(ResourceKind::Thread),
                Some("t"),
            ),
            (
                ErrorScope::Calendar { id: "c".into() },
                Some(ResourceKind::Calendar),
                Some("c"),
            ),
            (
                ErrorScope::Event {
                    id: crate::calendar::EventId("e".to_owned()),
                },
                Some(ResourceKind::Event),
                Some("e"),
            ),
            (
                ErrorScope::Contact { id: "p".into() },
                Some(ResourceKind::Contact),
                Some("p"),
            ),
            (ErrorScope::Submission { id: "s".into() }, None, Some("s")),
            (ErrorScope::CloudFile { id: "f".into() }, None, Some("f")),
            (
                ErrorScope::Filter {
                    id: crate::ServerFilterId("staging".into()),
                },
                Some(ResourceKind::Filter),
                Some("staging"),
            ),
            (ErrorScope::UploadSession, None, None),
            (ErrorScope::Account, None, None),
            (ErrorScope::Cursor(CursorScope::Account), None, None),
            (
                ErrorScope::Cursor(CursorScope::Folder(FolderId("folder".to_owned()))),
                None,
                None,
            ),
            (
                ErrorScope::CalendarCollection,
                Some(ResourceKind::Calendar),
                None,
            ),
            (
                ErrorScope::ContactCollection,
                Some(ResourceKind::Contact),
                None,
            ),
            (
                ErrorScope::DirectoryGateway {
                    url: "https://example.test/".into(),
                },
                None,
                None,
            ),
            (
                ErrorScope::Recipient {
                    address: "a@example.test".into(),
                },
                None,
                None,
            ),
        ];
        for (scope, resource, id) in cases {
            assert_eq!(scope.resource(), resource, "{scope:?}");
            assert_eq!(scope.object_id(), id, "{scope:?}");
        }
    }

    /// `scope_fields` is the single source for both the declared struct
    /// field count and the fields written, so pinning it pins the
    /// serialized shape. A count that overstates the fields written
    /// corrupts length-prefixed output.
    #[test]
    fn scope_fields_pin_the_serialized_shape() {
        let cases: Vec<(ErrorScope, Vec<(&str, &str)>)> = vec![
            (ErrorScope::Account, vec![("kind", "account")]),
            (
                ErrorScope::Namespace {
                    prefix: "Shared/".into(),
                },
                vec![("kind", "namespace"), ("prefix", "Shared/")],
            ),
            (
                ErrorScope::Submission { id: "s".into() },
                vec![("kind", "submission"), ("id", "s")],
            ),
            (
                ErrorScope::CloudFile { id: "f".into() },
                vec![("kind", "cloud_file"), ("id", "f")],
            ),
            (ErrorScope::UploadSession, vec![("kind", "upload_session")]),
            (
                ErrorScope::DirectoryGateway {
                    url: "https://dav.example.test/gal/".into(),
                },
                vec![
                    ("kind", "directory_gateway"),
                    ("url", "https://dav.example.test/gal/"),
                ],
            ),
            (
                ErrorScope::Recipient {
                    address: "a@example.test".into(),
                },
                vec![("kind", "recipient"), ("address", "a@example.test")],
            ),
            (
                ErrorScope::CalendarCollection,
                vec![("kind", "calendar_collection")],
            ),
            (
                ErrorScope::ContactCollection,
                vec![("kind", "contact_collection")],
            ),
            (
                ErrorScope::Mailbox { id: "b".into() },
                vec![("kind", "mailbox"), ("id", "b")],
            ),
            (
                ErrorScope::Message { id: "m".into() },
                vec![("kind", "message"), ("id", "m")],
            ),
            (
                ErrorScope::Thread { id: "t".into() },
                vec![("kind", "thread"), ("id", "t")],
            ),
            (
                ErrorScope::Calendar { id: "c".into() },
                vec![("kind", "calendar"), ("id", "c")],
            ),
            (
                ErrorScope::Event {
                    id: crate::EventId("e".into()),
                },
                vec![("kind", "event"), ("id", "e")],
            ),
            (
                ErrorScope::Contact { id: "p".into() },
                vec![("kind", "contact"), ("id", "p")],
            ),
            (
                ErrorScope::Cursor(CursorScope::Account),
                vec![("kind", "cursor"), ("scope_kind", "account")],
            ),
            (
                ErrorScope::Cursor(CursorScope::Type(ObjectType::Email)),
                vec![
                    ("kind", "cursor"),
                    ("scope_kind", "type"),
                    ("object_type", "email"),
                ],
            ),
            (
                ErrorScope::Cursor(CursorScope::Query(QueryId("q".into()))),
                vec![
                    ("kind", "cursor"),
                    ("scope_kind", "query"),
                    ("query_id", "q"),
                ],
            ),
            (
                ErrorScope::Cursor(CursorScope::Folder(FolderId("f".into()))),
                vec![
                    ("kind", "cursor"),
                    ("scope_kind", "folder"),
                    ("folder_id", "f"),
                ],
            ),
            (
                ErrorScope::Cursor(CursorScope::FolderType {
                    folder: FolderId("f".into()),
                    ty: ObjectType::Email,
                }),
                vec![
                    ("kind", "cursor"),
                    ("scope_kind", "folder_type"),
                    ("folder_id", "f"),
                    ("object_type", "email"),
                ],
            ),
        ];

        for (scope, expected) in cases {
            let fields = scope_fields(&scope);
            assert_eq!(
                fields.as_slice(),
                expected.as_slice(),
                "serialized projection for {scope:?}"
            );
        }
    }

    #[test]
    fn host_attachment_is_not_idempotent() {
        // An interrupted host may have created a partial/duplicate Drive item;
        // a blind retry is unsafe, so the operation must be non-idempotent.
        assert!(!AccountOperation::HostAttachment.is_idempotent());
    }

    #[test]
    fn directory_search_is_idempotent() {
        // A directory search is a read; a transport drop mid-search is safely
        // retryable, so it stays idempotent by omission from the exclusion set.
        assert!(AccountOperation::DirectorySearch.is_idempotent());
    }

    #[test]
    fn destructive_ops_are_not_idempotent() {
        // An in-flight drop on any of these must reconcile (probe the
        // target), not blind-retry. Regression guard for the table that
        // previously treated destroys/expunge/discard as idempotent while
        // moves were correctly excluded (shortlist #4).
        for op in [
            AccountOperation::BulkDestroy,
            AccountOperation::Expunge,
            AccountOperation::DraftDiscard,
            AccountOperation::CancelScheduledSend,
            AccountOperation::BulkMove,
            AccountOperation::MoveThread,
            AccountOperation::DeleteThread,
        ] {
            assert!(!op.is_idempotent(), "{op:?} must be non-idempotent");
        }
    }

    #[test]
    fn absolute_state_writes_stay_idempotent() {
        // Setting a flag/label/importance to an absolute target value is
        // idempotent: a blind same-request retry drives the target to the
        // same state. These must NOT be in the non-idempotent set (pinned by
        // the JMAP `UpdateFlags` contract test).
        for op in [
            AccountOperation::UpdateFlags,
            AccountOperation::SetKeyword,
            AccountOperation::SetLabelMembership,
            AccountOperation::SetCategory,
            AccountOperation::SetExtendedProperty,
            AccountOperation::SetImportance,
            AccountOperation::SetIsRead,
            // An in-place write on Graph and Gmail. JMAP saves a draft edit
            // as a replacement Email; its create and destroy legs narrow
            // their own errors to non-idempotent rather than this table.
            AccountOperation::DraftUpdate,
            AccountOperation::ContactUpdate,
            AccountOperation::EventUpdate,
            AccountOperation::IdentityUpdate,
            AccountOperation::VacationSet,
        ] {
            assert!(op.is_idempotent(), "{op:?} must stay idempotent");
        }
    }

    #[test]
    fn rename_is_not_an_absolute_state_write() {
        // IMAP `RENAME old new` keys on the old name, so replaying a rename
        // that already landed addresses a mailbox that is gone. It belongs
        // with the moves, not with the `*Update` family.
        assert!(!AccountOperation::ContainerRename.is_idempotent());
    }

    #[test]
    fn read_only_ops_remain_idempotent() {
        for op in [
            AccountOperation::Discover,
            AccountOperation::SyncInventory,
            AccountOperation::SyncChanges,
            AccountOperation::Hydrate,
            AccountOperation::OpenBlob,
            AccountOperation::Search,
            AccountOperation::ContactGet,
            AccountOperation::QuotaGet,
            AccountOperation::DirectoryGroupsList,
            AccountOperation::DirectoryGroupExpand,
        ] {
            assert!(op.is_idempotent(), "{op:?} must stay idempotent");
        }
    }
}
