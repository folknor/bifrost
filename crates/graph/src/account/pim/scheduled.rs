//! The doors over a send Exchange already holds: cancel, reschedule and
//! the listing.
//!
//! Exchange Online holds a deferred message as a mailbox item. After `/send`
//! it stays where it was submitted, still a draft, under its default
//! (mutable) id, with `mfSubmitted` set in `PidTagMessageFlags`. MS-OXCMSG
//! defines that flag as "marked for sending as a result of a call to the
//! RopSubmitMessage ROP" and always read-only for the client, so it is the
//! queue evidence every door here reads. While held, the item refuses PATCH
//! and move; deleting it stops the send. On delivery it moves to Sent Items
//! and its default id stops resolving, so a DELETE by a handle cannot reach
//! the Sent copy. Never request immutable ids for these items: they would
//! follow the message into Sent Items and lose that protection.
//!
//! The flag's meaning is documented. The rest is Exchange Online behaviour
//! reported by several independent clients from live mailboxes, not
//! documented by Microsoft and not probed by this project.

use std::collections::HashSet;
use std::time::{Duration, Instant, SystemTime};

use bifrost_types::{
    AccountError, AccountErrorBuilder, AccountOperation, Application, AttemptCause,
    CancelSendReceipt, Cause, CompensationOutcome, DiagnosticText, DraftHandle, DraftRestoration,
    ErrorScope, ObjectId, Page, PartialCommitBuilder, PrimaryCause, PrimaryLeg, RequestCause,
    ResourceKind, ScheduledSend, ScheduledSendHandle, SkippedScope, StepEffect, StepReplay,
    StepTargets, TargetRef, TargetRole,
};
use serde_json::{Value, json};

use super::common::*;
use super::containers::{container_is_trash, trash_container_id};
use super::drafts::*;
use super::search::search_mailboxes;
use super::send::*;
use crate::account::graph_error::{
    GraphErrorContext, into_account_error, invalid_account_error, unroutable_public_resource_error,
    unsupported_account_error,
};
use crate::account::mutate::skips_absent_message;
use crate::account::{GraphAccount, GraphClient};
use crate::client::Resource;
use crate::paging::PageWalk;
use crate::types::ODataCollection;

/// How long before its due time a held message must be deleted for the
/// deletion to count as a withdrawal. Exchange can already be transmitting a
/// message near its time while the mailbox item still exists. The width is a
/// conservative policy, not a documented Exchange boundary.
const RELEASE_MARGIN: Duration = Duration::from_secs(120);

/// `PidTagMessageFlags` and its `mfSubmitted` bit.
const MESSAGE_FLAGS: (&str, u32) = ("Integer", 0x0E07);
const MF_SUBMITTED: i64 = 0x4;
const DEFERRED_SEND_TIME: (&str, u32) = ("SystemTime", 0x3FEF);
/// `PidTagDeferredSendNumber` and `PidTagDeferredSendUnits`: a relative
/// deferral, from which the send time is recomputed at submission.
const DEFERRED_SEND_NUMBER: (&str, u32) = ("Integer", 0x3FEB);
const DEFERRED_SEND_UNITS: (&str, u32) = ("Integer", 0x3FEC);
/// `PidTagDeferredDeliveryTime`, which delays delivery separately.
const DEFERRED_DELIVERY_TIME: (&str, u32) = ("SystemTime", 0x000F);

fn property_id((kind, tag): (&str, u32)) -> String {
    format!("{kind} 0x{tag:04X}")
}

/// `$select` and `$expand` for [`QueueState::parse`].
fn state_query() -> String {
    let filter = [
        MESSAGE_FLAGS,
        DEFERRED_SEND_TIME,
        DEFERRED_SEND_NUMBER,
        DEFERRED_SEND_UNITS,
        DEFERRED_DELIVERY_TIME,
    ]
    .map(|property| format!("id eq '{}'", property_id(property)))
    .join(" or ");
    format!(
        "$select=id,isDraft,parentFolderId&$expand={}",
        bifrost_net::url::encode_query_value(&format!(
            "singleValueExtendedProperties($filter={filter})"
        ))
    )
}

/// The value of one expanded property. Graph answers with its own spelling
/// of the id (`SystemTime 0x3fef`, `Integer 0xe07`), so the type token and
/// the numeric tag are compared, not the text.
fn property<'a>(
    message: &'a Value,
    (kind, tag): (&str, u32),
) -> Result<Option<&'a str>, &'static str> {
    let Some(rows) = message.get("singleValueExtendedProperties") else {
        return Ok(None);
    };
    let rows = rows
        .as_array()
        .ok_or("singleValueExtendedProperties is not an array")?;
    let mut found = None;
    for row in rows {
        let id = row
            .get("id")
            .and_then(Value::as_str)
            .ok_or("extended property row has no string id")?;
        let Some((row_kind, row_tag)) = id.split_once(' ') else {
            continue;
        };
        let row_tag = row_tag.trim().to_ascii_lowercase();
        let row_tag = row_tag
            .strip_prefix("0x")
            .and_then(|digits| u32::from_str_radix(digits, 16).ok());
        if !row_kind.eq_ignore_ascii_case(kind) || row_tag != Some(tag) {
            continue;
        }
        let value = row
            .get("value")
            .and_then(Value::as_str)
            .ok_or("extended property row has no string value")?;
        if found.replace(value).is_some() {
            return Err("extended property returned twice");
        }
    }
    Ok(found)
}

/// What Exchange reports about one message's place in the send queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct QueueState {
    id: String,
    is_draft: bool,
    submitted: bool,
    /// When the message is due, `None` when it carries no readable time. The
    /// message is queued all the same, so it can still be listed and stopped.
    due: Option<SystemTime>,
    relative: bool,
    delivery_time: bool,
    parent: Option<String>,
}

impl QueueState {
    /// The flags are computed by the store for every message, so an answer
    /// without them cannot say whether the message is queued, and is refused
    /// rather than read as "not queued".
    fn parse(message: &Value) -> Result<Self, &'static str> {
        let id = message
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or("Graph message has no usable id")?
            .to_owned();
        let flags = property(message, MESSAGE_FLAGS)?
            .and_then(|flags| flags.trim().parse::<i64>().ok())
            .ok_or("Graph message has no readable message flags")?;
        let due = property(message, DEFERRED_SEND_TIME)?.and_then(parse_graph_datetime);
        Ok(Self {
            id,
            is_draft: message
                .get("isDraft")
                .and_then(Value::as_bool)
                .ok_or("Graph message has no isDraft")?,
            submitted: flags & MF_SUBMITTED != 0,
            due,
            relative: property(message, DEFERRED_SEND_NUMBER)?.is_some()
                || property(message, DEFERRED_SEND_UNITS)?.is_some(),
            delivery_time: property(message, DEFERRED_DELIVERY_TIME)?.is_some(),
            parent: message
                .get("parentFolderId")
                .and_then(Value::as_str)
                .filter(|parent| !parent.trim().is_empty())
                .map(str::to_owned),
        })
    }

    /// Exchange Online keeps a held message a draft, in Drafts and in the
    /// Outbox alike. A submitted message that is no longer one has gone out.
    fn held(&self) -> bool {
        self.submitted && self.is_draft
    }
}

/// What a message named as a draft is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DraftStanding {
    Open,
    /// Submitted, and still held by Exchange. A DELETE would stop the send.
    Queued,
    /// In Deleted Items, where a withdrawn send can keep its submitted flag.
    Discarded,
    /// Sent or received mail.
    NotADraft,
    /// Gone, for an operation that skips an absent target. Any other gets the
    /// error.
    Absent,
}

/// An upper bound on Exchange's clock, from the `lastModifiedDateTime` of a
/// write whose dispatch time is known. A slow client clock must not turn a
/// deletion at the due time into a proven withdrawal.
#[derive(Debug, Clone, Copy)]
struct StoreClock {
    store: SystemTime,
    wall: SystemTime,
    monotonic: Instant,
}

impl StoreClock {
    /// The latest time it can be now. The monotonic clock may stop while the
    /// host is suspended and the wall clock may be set back, so the larger
    /// elapsed time counts, and the local wall clock covers a store
    /// timestamp that did not move with the write.
    fn latest_now(&self) -> SystemTime {
        self.latest(self.monotonic.elapsed(), SystemTime::now())
    }

    fn latest(&self, monotonic: Duration, wall: SystemTime) -> SystemTime {
        let elapsed = monotonic.max(wall.duration_since(self.wall).unwrap_or_default());
        self.store
            .checked_add(elapsed)
            .map_or(wall, |t| t.max(wall))
    }
}

/// Whether a message due at `due` is still clear of [`RELEASE_MARGIN`].
fn clear_of_release(due: SystemTime, now: SystemTime) -> bool {
    now.checked_add(RELEASE_MARGIN).is_some_and(|t| t < due)
}

/// Why a held message has no replacement copy.
enum CopyFailure {
    /// Exchange made no copy.
    NotCreated(AccountError),
    /// A copy may exist, with an id this call never learned.
    Lost(AccountError),
    /// A copy exists that must not be used. `queued` is `None` when its
    /// state could not be read.
    Unusable {
        copy: DraftHandle,
        queued: Option<bool>,
        error: AccountError,
    },
}

/// One mailbox as one door sees it: its client, owner and operation.
#[derive(Clone, Copy)]
pub(super) struct SendQueue<'a> {
    account: &'a GraphAccount,
    client: &'a GraphClient,
    owner: Option<&'a str>,
    operation: AccountOperation,
}

impl<'a> SendQueue<'a> {
    pub(super) fn open(
        account: &'a GraphAccount,
        owner: Option<&'a str>,
        operation: AccountOperation,
    ) -> Result<Self, AccountError> {
        Ok(Self {
            account,
            client: draft_client(account, owner, operation)?,
            owner,
            operation,
        })
    }

    fn public_id(&self, native: &str) -> String {
        encode_scheduled_send_handle(self.owner, native)
    }

    fn scope(&self, native: &str) -> ErrorScope {
        ErrorScope::Message {
            id: ObjectId(self.public_id(native)),
        }
    }

    fn targets(&self, native: &str) -> StepTargets {
        StepTargets::complete(vec![TargetRef::new(
            TargetRole::Subject,
            self.scope(native),
        )])
    }

    fn context(&self, native: &str) -> GraphErrorContext {
        GraphErrorContext::graph(self.operation).with_scope(self.scope(native))
    }

    fn path(&self, native: &str) -> String {
        format!(
            "{}/messages/{}",
            self.client.api_path_prefix(),
            bifrost_net::url::encode_path_component(native)
        )
    }

    /// Read one message's queue state. The read writes nothing, so its
    /// failure can be retried whatever the door.
    async fn state(&self, native: &str) -> Result<QueueState, AccountError> {
        let answer: Value = self
            .client
            .get_json(
                Resource::Outlook,
                &format!("{}?{}", self.path(native), state_query()),
            )
            .await
            .map_err(|error| into_account_error(error, self.context(native).idempotent()))?;
        QueueState::parse(&answer)
            .and_then(|state| {
                if state.id == native {
                    Ok(state)
                } else {
                    Err("Graph message read answered for a different message")
                }
            })
            .map_err(|detail| {
                pim_protocol_error(
                    self.operation,
                    Some(self.scope(native)),
                    write_unsent(),
                    detail,
                )
            })
    }

    /// Whether the message sits in its mailbox's Deleted Items. A withdrawn
    /// message can keep its submitted flag there, and nothing sends it.
    async fn discarded(&self, state: &QueueState) -> Result<bool, AccountError> {
        let Some(parent) = &state.parent else {
            return Ok(false);
        };
        let trash = trash_container_id(
            self.account,
            self.owner,
            self.scope(&state.id),
            self.operation,
        )
        .await?;
        let parent = bifrost_types::ContainerId(crate::account::foreign::qualify_with_owner(
            self.owner, parent,
        ));
        Ok(container_is_trash(&parent, &trash, self.owner))
    }

    /// Judge what a draft door may do with a message, by its id.
    ///
    /// The state read is the last request made. With the Deleted Items id not
    /// cached, its lookup would leave time for a submission between the read
    /// and the write, so the state is read again after it. The lookup does not
    /// come first, because a message that is gone must settle without it.
    pub(super) async fn standing(&self, native: &str) -> Result<DraftStanding, AccountError> {
        for refreshed in [false, true] {
            let state = match self.state(native).await {
                Ok(state) => state,
                // Only this read speaks for the message. A missing Deleted
                // Items folder is reported under the same scope.
                Err(error) if skips_absent_message(&error, self.operation) => {
                    return Ok(DraftStanding::Absent);
                }
                Err(error) => return Err(error),
            };
            if state.parent.is_none() {
                return Err(pim_protocol_error(
                    self.operation,
                    Some(self.scope(native)),
                    write_unsent(),
                    "Graph message states no parent folder",
                ));
            }
            if !state.is_draft {
                return Ok(DraftStanding::NotADraft);
            }
            let known = refreshed
                || self
                    .account
                    .mailboxes
                    .cached_trash(self.owner)
                    .await
                    .is_some();
            let discarded = self.discarded(&state).await?;
            if known {
                return Ok(if discarded {
                    DraftStanding::Discarded
                } else if state.submitted {
                    DraftStanding::Queued
                } else {
                    DraftStanding::Open
                });
            }
        }
        unreachable!("the second read is judged")
    }

    /// The send named by the handle is not in the queue: delivered,
    /// withdrawn, or never submitted. Which one is not known.
    fn not_queued(&self, native: &str) -> AccountError {
        unroutable_public_resource_error(
            self.operation,
            self.scope(native),
            ResourceKind::Message,
            &self.public_id(native),
            "the message is no longer a queued send",
        )
    }

    fn refused(&self, native: &str, attempt: AttemptCause, detail: &'static str) -> AccountError {
        AccountErrorBuilder::new(PrimaryCause::Request(RequestCause::PreconditionFailed {
            detail: DiagnosticText::user_safe(detail),
        }))
        .push_cause(Cause::Attempt(attempt))
        .context(GraphErrorContext::graph(self.operation).identity())
        .operation(self.operation)
        .scope(self.scope(native))
        .try_build()
        .expect("valid account error classification")
    }

    /// Delete one message by its mutable id, once. Exchange moves it to
    /// Deleted Items, which ends the id: of two callers deleting one held
    /// message, the second finds nothing.
    async fn delete(&self, native: &str) -> Result<(), (AccountError, Application)> {
        self.client
            .delete(
                Resource::Outlook,
                &self.path(native),
                bifrost_net::ReplayPolicy::Never,
            )
            .await
            .map_err(|error| {
                let status = submission_status(&error);
                let leaf = into_account_error(error, self.context(native));
                let application = Application::from_http_submission(&leaf, status);
                (leaf, application)
            })?;
        evict_draft_etag(self.account, self.owner, &DraftHandle(native.to_owned())).await;
        Ok(())
    }

    /// Remove a copy this call made. An absent copy is removed.
    async fn remove_copy(&self, copy: &DraftHandle) -> Result<(), (AccountError, Application)> {
        match self.delete(&copy.0).await {
            Err((error, _))
                if matches!(error.kind(), bifrost_types::AccountErrorKind::NotFound(_)) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    /// Copy a held message into Drafts as an ordinary draft due at `at`.
    ///
    /// The server-side copy keeps recipients, Bcc, options and attachments
    /// of any size, which rebuilding the message through MIME would not. It
    /// inherits the timing properties, so both absolute times are rewritten,
    /// and any send-lookup token, which is replaced so an earlier send's
    /// lookup handle cannot resolve to it.
    ///
    /// The copy is visible in Drafts for a few requests, as the draft of
    /// every structured send is, and another client could edit it there.
    async fn copy(
        &self,
        state: &QueueState,
        at: SystemTime,
    ) -> Result<(DraftHandle, Option<StoreClock>), CopyFailure> {
        let time = graph_iso8601_utc(at, self.operation).map_err(CopyFailure::NotCreated)?;
        let token = new_send_draft_token().map_err(CopyFailure::NotCreated)?;
        let mut properties = vec![
            json!({ "id": DEFERRED_SEND_TIME_PROPERTY_ID, "value": time }),
            json!({ "id": SEND_DRAFT_PROPERTY_ID, "value": token }),
        ];
        if state.delivery_time {
            properties.push(json!({
                "id": property_id(DEFERRED_DELIVERY_TIME),
                "value": time,
            }));
        }
        let created: Value = self
            .client
            .post(
                Resource::Outlook,
                &format!("{}/copy", self.path(&state.id)),
                &json!({ "destinationId": "drafts" }),
                bifrost_net::ReplayPolicy::Never,
            )
            .await
            .map_err(|error| {
                let status = submission_status(&error);
                let leaf = into_account_error(error, self.context(&state.id));
                match Application::from_http_submission(&leaf, status) {
                    Application::Uncertain => CopyFailure::Lost(leaf),
                    _ => CopyFailure::NotCreated(leaf),
                }
            })?;
        let Some(copy) = created_draft_id(&created).filter(|id| *id != state.id) else {
            return Err(CopyFailure::Lost(pim_protocol_error(
                self.operation,
                Some(self.scope(&state.id)),
                acknowledged(),
                "Graph message copy did not return a new id",
            )));
        };
        let copy = DraftHandle(copy.to_owned());
        let unusable = |queued, error| CopyFailure::Unusable {
            copy: copy.clone(),
            queued,
            error,
        };
        // A copy that came out queued would be a second send of the message.
        let copied = self
            .state(&copy.0)
            .await
            .map_err(|error| unusable(None, error))?;
        if copied.submitted {
            return Err(unusable(
                Some(true),
                pim_protocol_error(
                    self.operation,
                    Some(self.scope(&copy.0)),
                    acknowledged(),
                    "Graph copied a queued message as a queued message",
                ),
            ));
        }
        let (wall, monotonic) = (SystemTime::now(), Instant::now());
        let stamped: Value = self
            .client
            .patch_json(
                Resource::Outlook,
                &self.path(&copy.0),
                &json!({ "singleValueExtendedProperties": properties }),
                bifrost_net::ReplayPolicy::Idempotent,
            )
            .await
            .map_err(|error| {
                unusable(
                    Some(false),
                    into_account_error(error, self.context(&copy.0)),
                )
            })?;
        let clock = stamped
            .get("lastModifiedDateTime")
            .and_then(Value::as_str)
            .and_then(parse_graph_datetime)
            .map(|store| StoreClock {
                store,
                wall,
                monotonic,
            });
        Ok((copy, clock))
    }

    /// Record a copy this call made beside the failure that ended it.
    /// `removal` is the cleanup, when one was attempted.
    fn record_copy(
        &self,
        leaf: AccountError,
        primary: PrimaryLeg,
        copy: &DraftHandle,
        replay: StepReplay,
        removal: Option<Result<(), (AccountError, Application)>>,
    ) -> AccountError {
        if matches!(removal, Some(Ok(()))) && primary.application != Application::Uncertain {
            return leaf;
        }
        let targets = self.targets(&copy.0);
        let mut record = PartialCommitBuilder::new(primary);
        let step = record.committed(StepEffect::Copied, targets.clone(), replay);
        if let Some(removal) = removal {
            record.compensation(
                StepEffect::Deleted,
                targets,
                vec![step],
                match removal {
                    Ok(()) => CompensationOutcome::Succeeded,
                    Err((error, _)) => CompensationOutcome::from_error(error),
                },
            );
        }
        finish_partial(leaf, record)
    }

    fn withdrawal(&self, native: &str, application: Application) -> PrimaryLeg {
        PrimaryLeg::new(
            StepEffect::Cancelled,
            self.targets(native),
            StepReplay::Blocking,
            application,
        )
    }
}

/// Stop a held send and return the message to Drafts.
///
/// The user asked for the send to stop, so restoring the draft never gets in
/// the way of that: near the due time the message is deleted at once, and a
/// failed copy does not prevent the deletion. Either way the message itself
/// stays recoverable in Deleted Items, which is why this deletes rather than
/// destroys.
pub(crate) async fn cancel_scheduled_send(
    account: GraphAccount,
    handle: ScheduledSendHandle,
) -> Result<CancelSendReceipt, AccountError> {
    let (owner, native) = decode_scheduled_send_handle(&handle.0);
    let queue = SendQueue::open(&account, owner, AccountOperation::CancelScheduledSend)?;
    let state = queue.state(native).await?;
    // Never delete on a handle alone: a message that is not queued is the
    // user's draft.
    if !state.held() {
        return Err(queue.not_queued(native));
    }
    let time_to_copy = state
        .due
        .is_some_and(|due| clear_of_release(due, SystemTime::now()));
    // The folder lookup may cost a request, so a cancel near the due time
    // makes it only from the cache, and its failure stops no cancel.
    let cheap = time_to_copy || account.mailboxes.cached_trash(owner).await.is_some();
    if cheap && matches!(queue.discarded(&state).await, Ok(true)) {
        return Err(queue.not_queued(native));
    }

    let mut clock = None;
    let mut draft = None;
    // A copy to take away again, and whether it is known not to be queued.
    let mut leftover = None;
    // The answer of a copy request that may have made a copy.
    let mut lost = None;
    let mut restoration = if !time_to_copy {
        DraftRestoration::NotAttempted
    } else if state.relative {
        // The copy would defer again when the user next sends it, by a rule
        // this door cannot clear.
        DraftRestoration::Refused
    } else {
        // Graph has no documented way to clear the deferred time, and a past
        // one sends at once, which is what the user expects of the draft
        // they get back.
        match queue.copy(&state, SystemTime::UNIX_EPOCH).await {
            Ok((copy, sample)) => {
                draft = Some(copy);
                clock = sample;
                DraftRestoration::Restored
            }
            Err(CopyFailure::NotCreated(_)) => DraftRestoration::Refused,
            Err(CopyFailure::Lost(error)) => {
                lost = Some(error);
                DraftRestoration::Unconfirmed
            }
            Err(CopyFailure::Unusable { copy, queued, .. }) => {
                leftover = Some((copy, queued == Some(false)));
                match queued {
                    None => DraftRestoration::Unconfirmed,
                    Some(_) => DraftRestoration::Refused,
                }
            }
        }
    };

    let deleted = queue.delete(native).await;
    let early = deleted.is_ok()
        && state
            .due
            .zip(clock)
            .is_some_and(|(due, clock)| clear_of_release(due, clock.latest_now()));
    // The known send comes first: cleaning up a copy may wait on a throttle.
    let leftover = match leftover {
        Some((copy, inert)) => {
            let removal = queue.remove_copy(&copy).await;
            Some((copy, inert, removal))
        }
        None => None,
    };
    match deleted {
        Ok(()) => {
            match leftover {
                Some((copy, false, Err((leaf, application)))) => {
                    // The copy may be a second queued send of this message,
                    // and it is still there.
                    let mut record =
                        PartialCommitBuilder::new(queue.withdrawal(&copy.0, application));
                    record.committed(
                        StepEffect::Deleted,
                        queue.targets(native),
                        StepReplay::Blocking,
                    );
                    return Err(finish_partial(leaf, record));
                }
                Some((_, true, Err(_))) => restoration = DraftRestoration::Unconfirmed,
                _ => {}
            }
            Ok(if early {
                CancelSendReceipt::Withdrawn(restoration)
            } else {
                CancelSendReceipt::WithdrawalUnconfirmed(restoration)
            })
        }
        Err((leaf, application)) => {
            let uncertain = application == Application::Uncertain;
            let primary = queue.withdrawal(native, application);
            if let Some(error) = lost {
                let mut record = PartialCommitBuilder::new(primary);
                record.failed_sibling(
                    Some(StepEffect::Copied),
                    StepTargets::unknown(),
                    StepReplay::Blocking,
                    Application::Uncertain,
                    error,
                );
                return Err(finish_partial(leaf, record));
            }
            Err(match (draft, leftover) {
                // The send may have been stopped, so the draft may be the
                // user's only editable copy.
                (Some(copy), _) if uncertain => {
                    queue.record_copy(leaf, primary, &copy, StepReplay::Repeatable, None)
                }
                (Some(copy), _) => {
                    let removal = queue.remove_copy(&copy).await;
                    queue.record_copy(leaf, primary, &copy, StepReplay::Repeatable, Some(removal))
                }
                (None, Some((copy, inert, removal))) => {
                    let replay = if inert {
                        StepReplay::Repeatable
                    } else {
                        StepReplay::Blocking
                    };
                    queue.record_copy(leaf, primary, &copy, replay, Some(removal))
                }
                (None, None) if uncertain => {
                    finish_partial(leaf, PartialCommitBuilder::new(primary))
                }
                (None, None) => leaf,
            })
        }
    }
}

/// Move a held send to a new time, by replacing it.
///
/// Exchange refuses a property write on a held message, so the new time goes
/// on a copy, the held message is deleted, and the copy is submitted. The
/// copy is submitted only after the deletion is proven early enough: a
/// duplicate reaching customers cannot be taken back, while a message left
/// in Drafts can still be sent. Every refusal before the deletion leaves the
/// original schedule as it was.
pub(crate) async fn reschedule_send(
    account: GraphAccount,
    handle: ScheduledSendHandle,
    scheduled: SystemTime,
) -> Result<ScheduledSendHandle, AccountError> {
    let operation = AccountOperation::RescheduleSend;
    validate_send_time(scheduled, operation)?;
    let (owner, native) = decode_scheduled_send_handle(&handle.0);
    let queue = SendQueue::open(&account, owner, operation)?;
    let state = queue.state(native).await?;
    if !state.held() || queue.discarded(&state).await? {
        return Err(queue.not_queued(native));
    }
    if state.relative {
        return Err(unsupported_account_error(operation)
            .into_builder()
            .unsupported_reason(bifrost_types::UnsupportedReason::RequestShape)
            .scope(queue.scope(native))
            .try_build()
            .expect("valid account error classification"));
    }
    const TOO_LATE: &str = "The message is about to be sent, so its send time was not changed.";
    let Some(due) = state
        .due
        .filter(|due| clear_of_release(*due, SystemTime::now()))
    else {
        return Err(queue.refused(native, write_unsent(), TOO_LATE));
    };

    let (copy, clock) = match queue.copy(&state, scheduled).await {
        Ok(copied) => copied,
        Err(CopyFailure::NotCreated(error)) => return Err(error),
        Err(CopyFailure::Lost(error)) => {
            // The send is still scheduled. A repeat could leave another copy,
            // so the user's Drafts are checked first.
            let record = PartialCommitBuilder::new(PrimaryLeg::new(
                StepEffect::Copied,
                StepTargets::unknown(),
                StepReplay::Blocking,
                Application::Uncertain,
            ));
            return Err(finish_partial(error, record));
        }
        Err(CopyFailure::Unusable {
            copy,
            queued,
            error,
        }) => {
            let removal = queue.remove_copy(&copy).await;
            if removal.is_ok() {
                return Err(error);
            }
            // Only a copy found unqueued was ever sent its new time.
            let (primary, replay) = if queued == Some(false) {
                let update = PrimaryLeg::new(
                    StepEffect::Updated,
                    queue.targets(&copy.0),
                    StepReplay::Repeatable,
                    Application::from_leaf(&error),
                );
                (update, StepReplay::Repeatable)
            } else {
                let read = PrimaryLeg::effectless(queue.targets(&copy.0));
                (read, StepReplay::Blocking)
            };
            return Err(queue.record_copy(error, primary, &copy, replay, Some(removal)));
        }
    };

    // Both times are judged on Exchange's clock before anything is
    // withdrawn: a client running slow would otherwise withdraw the send for
    // a time that has passed, which Exchange sends at once.
    let refusal = match clock.map(|clock| clock.latest_now()) {
        None => Some(pim_protocol_error(
            operation,
            Some(queue.scope(native)),
            write_unsent(),
            "Graph message update did not return a modification time",
        )),
        Some(now) if !clear_of_release(due, now) => {
            Some(queue.refused(native, write_unsent(), TOO_LATE))
        }
        // Graph is sent whole seconds, so the second itself must lie ahead.
        Some(now) if whole_second(scheduled) <= now => Some(invalid_account_error(
            operation,
            "scheduled send time passed before the message could be rescheduled",
        )),
        Some(_) => None,
    };
    if let Some(refusal) = refusal {
        let removal = queue.remove_copy(&copy).await;
        let primary = PrimaryLeg::effectless(queue.targets(native));
        return Err(queue.record_copy(
            refusal,
            primary,
            &copy,
            StepReplay::Repeatable,
            Some(removal),
        ));
    }

    if let Err((leaf, application)) = queue.delete(native).await {
        let primary = queue.withdrawal(native, application);
        let removal = if application == Application::Uncertain {
            None
        } else {
            Some(queue.remove_copy(&copy).await)
        };
        return Err(queue.record_copy(leaf, primary, &copy, StepReplay::Repeatable, removal));
    }
    if !clock.is_some_and(|clock| clear_of_release(due, clock.latest_now())) {
        return Err(queue.record_copy(
            queue.refused(
                native,
                acknowledged(),
                "The message was being sent while its time was changed, so it was not \
                 scheduled again. A copy is in Drafts.",
            ),
            queue.withdrawal(native, Application::Uncertain),
            &copy,
            StepReplay::Repeatable,
            None,
        ));
    }

    // The original is withdrawn. The copy is attempted whatever the clock
    // says now, since dropping it would leave nothing scheduled.
    send_draft_message(queue.client, &copy, operation)
        .await
        .map_err(|(leaf, application)| {
            let mut record = PartialCommitBuilder::new(PrimaryLeg::new(
                StepEffect::Submitted,
                queue.targets(&copy.0),
                StepReplay::Blocking,
                application,
            ));
            record.committed(
                StepEffect::Cancelled,
                queue.targets(native),
                StepReplay::Blocking,
            );
            record.committed(
                StepEffect::Copied,
                queue.targets(&copy.0),
                StepReplay::Repeatable,
            );
            finish_partial(leaf, record)
        })?;
    Ok(ScheduledSendHandle(queue.public_id(&copy.0)))
}

fn whole_second(at: SystemTime) -> SystemTime {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|since| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(since.as_secs())))
        .unwrap_or(at)
}

/// Every queued send of the primary and each configured shared mailbox.
///
/// A mailbox that cannot be read is a skipped scope: an Outlook user whose
/// delegated mailbox is unreachable still expects to see, and stop, their own
/// queued sends. Only a call that could read no mailbox is an error.
pub(crate) async fn scheduled_sends_list(
    account: GraphAccount,
) -> Result<Page<ScheduledSend>, AccountError> {
    let mut items = Vec::new();
    let mut skipped: Vec<SkippedScope> = Vec::new();
    let mut read_any = false;
    let shared = search_mailboxes(&account);
    for owner in std::iter::once(None).chain(shared.iter().map(|owner| Some(owner.as_str()))) {
        match queued_in(&account, owner).await {
            Ok(mut queued) => {
                read_any = true;
                items.append(&mut queued);
            }
            Err(error) => skipped.push(SkippedScope {
                scope: owner.map_or(ErrorScope::Account, |owner| ErrorScope::Owner {
                    id: owner.to_owned().into(),
                }),
                error,
            }),
        }
    }
    if !read_any {
        return Err(skipped.swap_remove(0).error);
    }
    Ok(Page::single(items, Vec::new(), skipped))
}

/// The queued sends of one mailbox.
///
/// The walk covers every folder, because Exchange holds a message wherever
/// it was submitted. A draft whose flags cannot be read fails the mailbox:
/// leaving it out would tell a consumer that a send it knew of is gone. The
/// pages are not one snapshot, so a send queued or released during the walk
/// may be missed until the next listing.
async fn queued_in(
    account: &GraphAccount,
    owner: Option<&str>,
) -> Result<Vec<ScheduledSend>, AccountError> {
    let operation = AccountOperation::ScheduledSendsList;
    let queue = SendQueue::open(account, owner, operation)?;
    let failed = |error| into_account_error(error, GraphErrorContext::graph(operation));
    let mut next = Some(
        queue
            .client
            .api_url(&format!(
                "{}/messages?$filter={}&{}&$top=100",
                queue.client.api_path_prefix(),
                bifrost_net::url::encode_query_value("isDraft eq true"),
                state_query(),
            ))
            .map_err(failed)?,
    );
    let mut walk = PageWalk::new("scheduled sends");
    let mut seen = HashSet::new();
    let mut queued = Vec::new();
    while let Some(url) = next {
        walk.enter(&url).map_err(failed)?;
        let page: ODataCollection<Value> = queue
            .client
            .get(Resource::Outlook, &url)
            .await
            .map_err(failed)?;
        for row in &page.value {
            let state = QueueState::parse(row)
                .map_err(|detail| pim_protocol_error(operation, None, acknowledged(), detail))?;
            if state.held() && !queue.discarded(&state).await? && seen.insert(state.id.clone()) {
                let id = queue.public_id(&state.id);
                queued.push(ScheduledSend::new(
                    ScheduledSendHandle(id.clone()),
                    Some(ObjectId(id)),
                    state.due,
                ));
            }
        }
        next = queue
            .client
            .admit_next(page.next_link.as_ref())
            .map_err(failed)?;
    }
    Ok(queued)
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    /// A client clock five minutes slow, then a host suspended for five
    /// minutes with its monotonic clock stopped: neither may make the store's
    /// present look earlier than it is.
    #[test]
    fn the_store_clock_bound_survives_a_slow_wall_clock_and_a_suspend() {
        let minute = Duration::from_secs(60);
        let store = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let clock = StoreClock {
            store,
            wall: store - 5 * minute,
            monotonic: Instant::now(),
        };
        assert_eq!(
            clock.latest(minute, store - 4 * minute),
            store + minute,
            "awake"
        );
        assert_eq!(
            clock.latest(Duration::from_secs(1), store),
            store + 5 * minute,
            "suspended"
        );
        // A store timestamp left behind by the write falls back on the wall.
        assert_eq!(
            clock.latest(Duration::ZERO, store + 9 * minute),
            store + 14 * minute
        );
    }
}
