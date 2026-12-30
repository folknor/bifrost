//! Email/set execution and per-target answers shared by bulk and single doors.
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::core::{
    capability::Capability, method::JmapMethod, request::Request, response::Response,
};
use bifrost_types::{BulkAdmissionGate, BulkStop};
use futures::StreamExt;

use super::state_cache;
use crate::core::capability::Submission;
use crate::core::query::Filter;
use crate::core::{answer::IdAnswer, id::ObjectState, set::SetResponse};
use crate::email::keyword::Keyword;
use crate::email::{Email, EmailGet, EmailId, EmailSet, Property};
use crate::email_submission::{
    EmailSubmissionGet, EmailSubmissionQuery, Property as SubmissionProperty, UndoStatus,
    query::Filter as SubmissionFilter,
};
use crate::mailbox::MailboxId;
use bifrost_types::{
    AccountError, AccountOperation, BatchFailure, BatchSuccess, ErrorScope, ItemOutcome,
    MutationSuccess, ObjectId,
};
type MailAccount = super::registry::Slot;

#[derive(Clone)]
pub(super) struct BulkDispatch {
    pub(super) stop: BulkStop,
    gate: Arc<BulkAdmissionGate>,
}

impl BulkDispatch {
    pub(super) fn new(stop: BulkStop, gate: Arc<BulkAdmissionGate>) -> Self {
        gate.register(&stop);
        Self { stop, gate }
    }
}

async fn send<C: Capability>(
    request: Request<'_, C>,
    bulk: Option<&BulkDispatch>,
) -> Option<crate::Result<Response>> {
    let Some(bulk) = bulk else {
        return Some(request.send().await);
    };
    let admitted = Arc::new(AtomicBool::new(false));
    let refused = Arc::new(AtomicBool::new(false));
    let guard = {
        let bulk = bulk.clone();
        let admitted = Arc::clone(&admitted);
        let refused = Arc::clone(&refused);
        Box::new(move || {
            let allowed = bulk.gate.try_admit(&bulk.stop);
            if allowed {
                admitted.store(true, Ordering::Relaxed);
            } else {
                refused.store(true, Ordering::Relaxed);
            }
            allowed
        })
    };
    let mut response = std::pin::pin!(request.send_guarded(guard));
    // Release admission waits promptly at stop. Once a wire attempt was
    // admitted, keep its evidence and let the dispatch guard fence retries.
    tokio::select! {
        biased;
        () = bulk.stop.stopped() => {
            if admitted.load(Ordering::Relaxed) {
                Some(response.await)
            } else {
                None
            }
        }
        result = &mut response => {
            if (bulk.stop.is_stopped() || refused.load(Ordering::Relaxed))
                && !admitted.load(Ordering::Relaxed)
            {
                None
            } else {
                Some(result)
            }
        }
    }
}

async fn call<M: JmapMethod>(
    mail: &super::registry::Slot<M::Cap>,
    method: M,
    bulk: Option<&BulkDispatch>,
) -> Option<crate::Result<M::Response>> {
    let mut request = mail.build();
    let handle = match request.call(method) {
        Ok(handle) => handle,
        Err(error) => return Some(Err(error)),
    };
    send(request, bulk).await.map(|result| result?.get(&handle))
}

/// Outlook users expect narrow edits to survive unrelated mailbox activity.
/// Caller versions and read-dependent selections retain their exact guard:
/// refreshing either could overwrite an edit or destroy a message moved out of Trash.
#[derive(Clone, Copy)]
pub(super) enum Guard<'a> {
    Unconditional,
    Exact(&'a crate::core::id::ObjectState<Email>),
}

impl Guard<'_> {
    pub(super) fn is_guarded(self) -> bool {
        !matches!(self, Self::Unconditional)
    }
}

/// Bifrost reserves every Email keyword beginning with `$bifrost-`, including
/// markers such as `$bifrost-held`, `$bifrost-sent-for-<digest>` and
/// `$bifrost-consumed`. RFC 8621 keywords are case-insensitive, so the
/// prefix match is too.
///
/// The namespace is private: caller flag writes naming it are refused
/// (`reserved_flag_refusal`), and the public flag views (hydrated messages,
/// flags-only hydration, the inventory flags hash) leave it out, so a
/// client that reads a message's flags, edits one and writes the set back
/// never trips the refusal, and a marker bifrost writes never shows up as
/// a user flag change.
pub(crate) use bifrost_types::compose::draft_markers::is_reserved_keyword;

/// The Email's keywords a consumer sees as its flags: every keyword outside
/// the reserved namespace.
pub(crate) fn public_keywords(email: &Email) -> Vec<&str> {
    let mut keywords = email.keywords();
    keywords.retain(|keyword| !is_reserved_keyword(keyword));
    keywords
}

/// The keywords an Email passes on to the one bifrost writes in its place
/// (an edited draft, a restamped send): the user's flags and labels, which
/// an Outlook user expects to stay with the message. A reserved marker
/// states a fact about the Email it is on and never travels; the writer adds
/// the markers of the new Email itself. A `sent-for` link carried onto an
/// edited draft would pass that draft's send off as another draft's.
pub(crate) fn inherited_keywords(
    email: &Email,
) -> impl Iterator<Item = crate::email::keyword::Keyword> {
    public_keywords(email).into_iter().map(|keyword| {
        crate::email::keyword::Keyword::parse(keyword).expect("decoded Email keyword")
    })
}

/// Refuse a caller flag operation that names a reserved keyword. Shared by
/// every caller flag door (bulk, versioned bulk and `set_keyword`), so none
/// of them can forge or strip a marker bifrost's own lifecycle rules read.
pub(crate) fn reserved_flag_refusal(
    op: &bifrost_types::FlagOp,
    operation: AccountOperation,
) -> Option<bifrost_types::AccountError> {
    use bifrost_types::FlagOp;
    let named: Vec<&bifrost_types::Flag> = match op {
        FlagOp::Add(flags) | FlagOp::Remove(flags) | FlagOp::Set(flags) => flags.iter().collect(),
        FlagOp::Patch { add, remove } => add.iter().chain(remove.iter()).collect(),
        _ => Vec::new(),
    };
    named
        .into_iter()
        .any(|flag| is_reserved_keyword(flag))
        .then(|| {
            super::error::unsupported_error(
                operation,
                None,
                bifrost_types::UnsupportedReason::FlagOperation,
                "keywords beginning with $bifrost- are reserved for bifrost's own markers",
            )
        })
}

pub(super) async fn execute(
    mail: &MailAccount,
    guard: Guard<'_>,
    make_set: impl FnOnce() -> crate::Result<EmailSet>,
) -> crate::Result<crate::core::set::SetResponse<Email>> {
    execute_guarded(mail, guard, None, make_set)
        .await
        .expect("a single write has no bulk stop")
}

pub(super) async fn execute_guarded(
    mail: &MailAccount,
    guard: Guard<'_>,
    bulk: Option<&BulkDispatch>,
    make_set: impl FnOnce() -> crate::Result<EmailSet>,
) -> Option<crate::Result<SetResponse<Email>>> {
    if bulk.is_some_and(|bulk| bulk.stop.is_stopped()) {
        return None;
    }
    let set = match make_set() {
        Ok(set) => set,
        Err(error) => return Some(Err(error)),
    };
    let set = match guard {
        Guard::Unconditional => set,
        Guard::Exact(state) => set.if_in_state(state.clone()),
    };
    let response = call(mail, set, bulk).await?;
    if let Ok(response) = &response {
        mail.email_states
            .observe_set(state_cache::set_transition(
                response.old_state(),
                response.new_state(),
            ))
            .await;
    }
    Some(response)
}

/// One answer vocabulary for every mail-set front end. A vanished target
/// is Skipped under the shared absent-target policy: an Outlook user expects
/// it gone from view, without an error or a claim that this call moved it.
/// Partial-commit adapters record Applied writes only, never skipped targets.
pub(super) fn classify_set_response(
    raw: crate::Result<()>,
    id: ObjectId,
    operation: AccountOperation,
) -> ItemOutcome<MutationSuccess> {
    match raw {
        Ok(()) => ItemOutcome::Succeeded(BatchSuccess::new(id.clone(), MutationSuccess::Applied)),
        Err(crate::Error::Set(set_error)) => {
            let ctx = super::error::JmapErrorContext::new(operation);
            let item_scope = Some(ErrorScope::Message {
                id: (id.0.clone()).into(),
            });
            // Only notFound names the mutation subject. blobNotFound names
            // missing input content and cannot establish that the mail is gone.
            if matches!(
                set_error.error_type(),
                crate::core::set::SetErrorType::NotFound
            ) && operation.skips_absent_target()
            {
                ItemOutcome::Succeeded(BatchSuccess::new(id.clone(), MutationSuccess::Skipped))
            } else {
                ItemOutcome::Failed(BatchFailure::new(
                    id.clone(),
                    super::error::set_error_to_account_error(set_error, ctx, item_scope),
                ))
            }
        }
        Err(err) => ItemOutcome::Failed(BatchFailure::new(
            id.clone(),
            super::error::into_account_error(
                err,
                super::error::JmapErrorContext::new(operation).with_scope(ErrorScope::Message {
                    id: (id.0.clone()).into(),
                }),
            ),
        )),
    }
}

pub(super) enum Eligibility {
    Ready(Vec<Keyword>),
    Stopped,
    Skip,
    Refused(AccountError),
}

pub(super) struct EligibleWrite {
    pub(super) targets: Vec<(EmailId, Eligibility)>,
    pub(super) response: Option<crate::Result<SetResponse<Email>>>,
}

pub(super) fn message_scope(mail: &MailAccount, id: &EmailId) -> ErrorScope {
    ErrorScope::Message {
        id: ObjectId(mail.public_id(id.as_str())),
    }
}

fn read_refusal(
    mail: &MailAccount,
    id: &EmailId,
    operation: AccountOperation,
    error: crate::Error,
) -> AccountError {
    super::error::into_account_error(
        error,
        super::error::JmapErrorContext::new(operation).with_scope(message_scope(mail, id)),
    )
    .into_builder()
    .idempotency_override(true)
    .try_build()
    .expect("valid eligibility read refusal")
}

fn scoped_read_refusal(mail: &MailAccount, id: &EmailId, error: AccountError) -> AccountError {
    error
        .into_builder()
        .scope(message_scope(mail, id))
        .idempotency_override(true)
        .try_build()
        .expect("valid eligibility read refusal")
}

fn scheduled_refusal(mail: &MailAccount, id: &EmailId, operation: AccountOperation) -> Eligibility {
    Eligibility::Refused(super::error::unsupported_error(
        operation,
        Some(message_scope(mail, id)),
        bifrost_types::UnsupportedReason::RequestShape,
        "a scheduled send; cancel or reschedule it from the scheduled queue",
    ))
}

enum PendingPage {
    Complete(HashSet<EmailId>),
    Overflow,
    /// The submissions changed while they were read.
    Unsettled(crate::Error),
    /// The server cannot run the filter.
    UnsupportedFilter,
}

/// The submissions `emails` are asked about. A server may filter `undoStatus`
/// by the value it stored when it accepted a submission and compute the one
/// `EmailSubmission/get` answers: Stalwart up to 0.15.5 at least stores
/// `final` for a message that waits in its queue. So the query only leaves
/// out canceled ones, and the rows say which are pending.
fn submissions_naming(emails: &[EmailId], limit: usize, any_status: bool) -> EmailSubmissionQuery {
    let named = SubmissionFilter::email_ids(emails.iter().cloned());
    let query = EmailSubmissionQuery::new();
    let query = if any_status {
        query.filter(named)
    } else {
        query.filter(Filter::and([
            Filter::from(named),
            Filter::or([
                SubmissionFilter::undo_status(UndoStatus::Pending),
                SubmissionFilter::undo_status(UndoStatus::Final),
            ]),
        ]))
    };
    query.limit(limit).calculate_total(true)
}

type SubmissionPage = crate::core::query::QueryResponse<crate::email_submission::EmailSubmission>;

/// Whether `page` is a usable first page, and lists all there is.
fn first_page_complete(page: &SubmissionPage, limit: usize) -> crate::Result<bool> {
    let ids = page.ids();
    let applied = page.limit().unwrap_or(limit).min(limit);
    if page.position() != 0
        || ids.len() > applied
        || page.total().is_some_and(|total| total < ids.len())
        || ids.iter().any(|id| id.as_str().is_empty())
        || ids.iter().collect::<HashSet<_>>().len() != ids.len()
    {
        return Err(crate::Error::MissingResponseField(
            "a valid first EmailSubmission/query page",
        ));
    }
    Ok(page
        .total()
        .map_or(ids.len() < applied, |total| total == ids.len()))
}

fn is_unsupported_filter(error: &crate::Error) -> bool {
    matches!(error, crate::Error::Method(method)
        if matches!(method.error_type(), crate::core::error::MethodErrorType::UnsupportedFilter))
}

/// Which of `emails` a pending submission names. One that is in the queue
/// under a submission no row showed would lose its protection, so an Email
/// counts as free only when the same submissions are still all there are
/// after their rows were read.
async fn pending_page(
    owner: &super::registry::Slot<Submission>,
    emails: &[EmailId],
    limit: usize,
    any_status: bool,
    bulk: Option<&BulkDispatch>,
) -> Option<crate::Result<PendingPage>> {
    let mut request = owner.build();
    let calls = (|| {
        let query = request.call(submissions_naming(emails, limit, any_status))?;
        // JMAP includes id even when it is not requested.
        let get = request.call(
            EmailSubmissionGet::new()
                .ids_ref(query.result_reference("/ids"))
                .properties([SubmissionProperty::EmailId, SubmissionProperty::UndoStatus]),
        )?;
        Ok((query, get))
    })();
    let (query, get) = match calls {
        Ok(calls) => calls,
        Err(error) => return Some(Err(error)),
    };
    let mut response = match send(request, bulk).await? {
        Ok(response) => response,
        Err(error) => return Some(Err(error)),
    };
    let read = (|| {
        let page = match response.get(&query) {
            Err(error) if !any_status && is_unsupported_filter(&error) => {
                return Ok(Err(PendingPage::UnsupportedFilter));
            }
            page => page?,
        };
        let complete = first_page_complete(&page, limit)?;
        let ids = page.into_ids();
        let rows = response.get(&get)?;
        let mut pending = HashSet::new();
        for id in &ids {
            let answer = rows.answer(id, |row| row.id() == Some(id));
            if matches!(answer, IdAnswer::NotFound(_)) {
                // A vanished Submission leaves the Email's eligibility unknown.
                return Ok(Err(PendingPage::Unsettled(crate::Error::IdUnanswered {
                    id: id.to_string(),
                    context: rows.answer_context,
                })));
            }
            let row = answer.into_result(id.as_str(), rows.answer_context)?;
            let email = row.email_id().filter(|id| emails.contains(id)).ok_or(
                crate::Error::MissingResponseField("a matching EmailSubmission/get emailId"),
            )?;
            match row.undo_status() {
                Some(UndoStatus::Pending) => {
                    pending.insert(email.clone());
                }
                Some(UndoStatus::Final | UndoStatus::Canceled) => {}
                _ => {
                    return Err(crate::Error::MissingResponseField(
                        "a readable EmailSubmission/get undoStatus",
                    ));
                }
            }
        }
        // For one Email a single correlated pending row proves the refusal,
        // regardless of how many additional submissions the query matched.
        if emails.iter().all(|email| pending.contains(email)) || (complete && ids.is_empty()) {
            return Ok(Err(PendingPage::Complete(pending)));
        }
        if complete {
            Ok(Ok((ids, pending, rows.answer_context)))
        } else if emails.len() > 1 {
            Ok(Err(PendingPage::Overflow))
        } else {
            Err(crate::Error::MissingResponseField(
                "a complete EmailSubmission/query result",
            ))
        }
    })();
    let (ids, pending, context) = match read {
        Ok(Ok(open)) => open,
        Ok(Err(page)) => return Some(Ok(page)),
        Err(error) => return Some(Err(error)),
    };
    let again = call(owner, submissions_naming(emails, limit, any_status), bulk).await?;
    Some(again.and_then(|page| {
        let complete = first_page_complete(&page, limit)?;
        let before: HashSet<_> = ids.iter().collect();
        let after: HashSet<_> = page.ids().iter().collect();
        match before.symmetric_difference(&after).next() {
            None if complete => Ok(PendingPage::Complete(pending)),
            changed => Ok(PendingPage::Unsettled(crate::Error::IdUnanswered {
                id: changed.map_or_else(String::new, ToString::to_string),
                context,
            })),
        }
    }))
}

/// [`pending_page`], once more when the submissions changed, and without the
/// status filter on a server that cannot run it.
async fn pending_submissions(
    owner: &super::registry::Slot<Submission>,
    emails: &[EmailId],
    limit: usize,
    bulk: Option<&BulkDispatch>,
) -> Option<crate::Result<PendingPage>> {
    let mut any_status = false;
    let mut retried = false;
    loop {
        match pending_page(owner, emails, limit, any_status, bulk).await? {
            Ok(PendingPage::UnsupportedFilter) => any_status = true,
            Ok(PendingPage::Unsettled(error)) if retried => return Some(Err(error)),
            Ok(PendingPage::Unsettled(_)) => retried = true,
            page => return Some(page),
        }
    }
}

/// Whether a pending submission names each of `emails`. More submissions than
/// one page holds split the Emails in halves, so a failure stays with the
/// part it hit. `None`: the bulk was stopped before it was known.
async fn queued(
    owner: &super::registry::Slot<Submission>,
    mut emails: Vec<EmailId>,
    limit: usize,
    bulk: Option<&BulkDispatch>,
    map_error: impl Fn(crate::Error) -> AccountError,
) -> HashMap<EmailId, Option<Result<bool, AccountError>>> {
    emails.sort_unstable_by(|left, right| left.as_str().cmp(right.as_str()));
    emails.dedup();
    let mut found = HashMap::with_capacity(emails.len());
    let mut parts = vec![emails];
    while let Some(mut part) = parts.pop() {
        let page = pending_submissions(owner, &part, limit, bulk)
            .await
            .map(|page| page.map_err(&map_error));
        if matches!(page, Some(Ok(PendingPage::Overflow))) {
            let rest = part.split_off(part.len().div_ceil(2));
            parts.extend([rest, part]);
            continue;
        }
        for email in part {
            let answer = page.as_ref().map(|page| match page {
                Ok(PendingPage::Complete(pending)) => Ok(pending.contains(&email)),
                Err(error) => Err(error.clone()),
                Ok(_) => unreachable!("every other page was resolved above"),
            });
            found.insert(email, answer);
        }
    }
    found
}

fn checks_pending(mail: &MailAccount, operation: AccountOperation) -> bool {
    matches!(
        operation,
        AccountOperation::BulkMove
            | AccountOperation::BulkDestroy
            | AccountOperation::AddToContainer
            | AccountOperation::RemoveFromContainer
    ) && mail
        .client()
        .session()
        .account(mail.id_str())
        .and_then(|account| account.submission_capabilities())
        .is_some()
}

pub(super) enum EligibilityEvent {
    Retry,
    Decided(usize, Eligibility),
    Written(Vec<usize>, Box<crate::Result<SetResponse<Email>>>),
}

pub(super) async fn write_eligible(
    mail: &MailAccount,
    ids: &[EmailId],
    operation: AccountOperation,
    in_mailbox: Option<&MailboxId>,
    make_set: impl Fn(&[(EmailId, &[Keyword])]) -> crate::Result<EmailSet> + Send + Sync,
) -> EligibleWrite {
    let mut events = eligible_writes(mail, ids, operation, None, in_mailbox, None, make_set);
    let mut targets = Vec::with_capacity(ids.len());
    let mut response = None;
    while let Some(event) = events.next().await {
        match event {
            EligibilityEvent::Retry => targets.clear(),
            EligibilityEvent::Decided(index, decision) => targets.push((index, decision)),
            EligibilityEvent::Written(indices, result) => {
                targets.extend(
                    indices
                        .into_iter()
                        .map(|index| (index, Eligibility::Ready(Vec::new()))),
                );
                response = Some(*result);
            }
        }
    }
    targets.sort_unstable_by_key(|(index, _)| *index);
    EligibleWrite {
        targets: targets
            .into_iter()
            .map(|(index, decision)| (ids[index].clone(), decision))
            .collect(),
        response,
    }
}

type EligibilityStream<'a> =
    std::pin::Pin<Box<dyn futures::Stream<Item = EligibilityEvent> + Send + 'a>>;

#[allow(clippy::too_many_arguments)]
pub(super) fn eligible_writes<'a>(
    mail: &'a MailAccount,
    ids: &'a [EmailId],
    operation: AccountOperation,
    expected: Option<&'a ObjectState<Email>>,
    in_mailbox: Option<&'a MailboxId>,
    bulk: Option<&'a BulkDispatch>,
    make_set: impl Fn(&[(EmailId, &[Keyword])]) -> crate::Result<EmailSet> + Send + Sync + 'a,
) -> EligibilityStream<'a> {
    Box::pin(async_stream::stream! {
        // Bulk publishes final decisions before another request, then
        // retries only undecided targets. The single-operation collector
        // rebuilds its entire selection before exposing any results.
        let mut remaining: Vec<_> = (0..ids.len()).collect();
        for retry in [expected.is_none(), false] {
            let cached_before_read = mail.email_states.guard().await;
            let mut state = expected.cloned();
            let mut conflict = false;
            let mut targets = Vec::with_capacity(remaining.len());
            for chunk in remaining.chunks(mail.limits.max_objects_in_get.get()) {
                let mut properties = vec![Property::Id, Property::Keywords];
                if in_mailbox.is_some() {
                    properties.push(Property::MailboxIds);
                }
                let response = call(
                    mail,
                    EmailGet::new().ids(chunk.iter().map(|&i| ids[i].clone())).properties(properties),
                    bulk,
                ).await;
                let response = match response {
                    Some(Ok(response)) => response,
                    Some(Err(error)) => {
                        let error = super::error::into_account_error(
                            error, super::error::JmapErrorContext::new(operation),
                        );
                        for &index in chunk {
                            let scoped = scoped_read_refusal(mail, &ids[index], error.clone());
                            yield EligibilityEvent::Decided(index, Eligibility::Refused(scoped));
                        }
                        continue;
                    }
                    None => {
                        for &index in chunk {
                            yield EligibilityEvent::Decided(index, Eligibility::Stopped);
                        }
                        continue;
                    }
                };
                let observation = response.state();
                for &index in chunk {
                    let id = &ids[index];
                    let answer = response.answer(id, |email| email.id() == Some(id));
                    let decision = match answer {
                        IdAnswer::NotFound(_) if operation.skips_absent_target() => Eligibility::Skip,
                        IdAnswer::Ok(email) if observation.is_empty() || !email.has_keywords() => {
                            let field = if observation.is_empty() {
                                "nonempty Email/get state"
                            } else {
                                "Email keywords"
                            };
                            Eligibility::Refused(read_refusal(
                                mail,
                                id,
                                operation,
                                crate::Error::MissingResponseField(field),
                            ))
                        }
                        // A held Email, or one under a reschedule claim: a
                        // filed schedule mid-reschedule has no pending row
                        // between its cancel and its replacement, and only its
                        // markers, read under this write's own guard, fence it.
                        IdAnswer::Ok(email)
                            if super::pim::held_send::carries_hold(email)
                                || !super::pim::held_send::operation_markers(email).is_empty() =>
                        {
                            scheduled_refusal(mail, id, operation)
                        }
                        IdAnswer::Ok(email) if in_mailbox.is_some() && !email.has_mailbox_ids() => {
                            Eligibility::Refused(read_refusal(
                                mail,
                                id,
                                operation,
                                crate::Error::MissingResponseField("Email mailboxIds"),
                            ))
                        }
                        IdAnswer::Ok(email)
                            if in_mailbox
                                .is_some_and(|mailbox| !email.mailbox_ids().contains(&mailbox)) =>
                        {
                            Eligibility::Skip
                        }
                        IdAnswer::Ok(email) => {
                            let state = state.get_or_insert_with(|| observation.clone());
                            conflict |= state != observation;
                            Eligibility::Ready(
                                email
                                    .keywords
                                    .iter()
                                    .flat_map(crate::core::object_set::ObjectSet::iter)
                                    .filter(|keyword| is_reserved_keyword(keyword.as_str()))
                                    .cloned()
                                    .collect(),
                            )
                        }
                        other => Eligibility::Refused(read_refusal(
                            mail,
                            id,
                            operation,
                            other
                                .into_result(id.as_str(), response.answer_context)
                                .expect_err("no correlated success"),
                        )),
                    };
                    match decision {
                        Eligibility::Ready(keywords) => targets.push((index, keywords)),
                        decision => yield EligibilityEvent::Decided(index, decision),
                    }
                }
            }

            if targets.is_empty() {
                return;
            }
            if conflict {
                if retry {
                    if bulk.is_some() {
                        remaining = targets.into_iter().map(|(index, _)| index).collect();
                    } else {
                        yield EligibilityEvent::Retry;
                    }
                    continue;
                }
                for (index, _) in targets {
                    yield EligibilityEvent::Decided(index, Eligibility::Refused(
                        super::error::eligibility_conflict(operation, message_scope(mail, &ids[index])),
                    ));
                }
                return;
            }

            // Moving a scheduled message to Trash looks like cancellation to
            // an Outlook user. Require proof before the write.
            if checks_pending(mail, operation) {
                let context = super::error::JmapErrorContext::new(operation);
                let map_error = |error| super::error::into_account_error(error, context.clone());
                let emails: Vec<_> = targets.iter().map(|(i, _)| ids[*i].clone()).collect();
                let answers = match mail.view::<Submission>() {
                    Ok(owner) => {
                        let limit = mail.limits.max_objects_in_get.get();
                        queued(&owner, emails, limit, bulk, map_error).await
                    }
                    Err(error) => {
                        let error = map_error(error);
                        emails.into_iter().map(|id| (id, Some(Err(error.clone())))).collect()
                    }
                };
                let mut ready = Vec::with_capacity(targets.len());
                for (index, keywords) in targets {
                    let id = &ids[index];
                    let decision = match answers.get(id).expect("every target was asked about") {
                        Some(Ok(false)) => {
                            ready.push((index, keywords));
                            continue;
                        }
                        Some(Ok(true)) => scheduled_refusal(mail, id, operation),
                        Some(Err(error)) => {
                            Eligibility::Refused(scoped_read_refusal(mail, id, error.clone()))
                        }
                        None => Eligibility::Stopped,
                    };
                    yield EligibilityEvent::Decided(index, decision);
                }
                targets = ready;
            }

            if targets.is_empty() {
                return;
            }
            let state = state.as_ref().expect("ready targets have a common state");
            mail.email_states.observe_probe(cached_before_read.as_ref(), state.clone()).await;
            let ready: Vec<_> = targets.iter().map(|(i, keywords)| (ids[*i].clone(), keywords.as_slice())).collect();
            let response = execute_guarded(mail, Guard::Exact(state), bulk, || make_set(&ready)).await;
            let indices = targets.into_iter().map(|(index, _)| index);
            match response {
                Some(Err(error)) if retry && super::error::is_state_mismatch(&error) => {
                    if bulk.is_some() {
                        remaining = indices.collect();
                    } else {
                        yield EligibilityEvent::Retry;
                    }
                    continue;
                }
                Some(response) => yield EligibilityEvent::Written(indices.collect(), Box::new(response)),
                None => {
                    for index in indices {
                        yield EligibilityEvent::Decided(index, Eligibility::Stopped);
                    }
                }
            }
            return;
        }
    })
}

pub(crate) async fn probe_email_state(
    mail: &MailAccount,
) -> crate::Result<crate::core::id::ObjectState<Email>> {
    let state = mail
        .call(EmailGet::new().ids(Vec::<EmailId>::new()))
        .await?
        .into_state();
    // An Outlook user expects a usable concurrency guard, never an empty token.
    if state.as_str().is_empty() {
        return Err(crate::Error::MissingResponseField(
            "nonempty Email/get state",
        ));
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reserved_namespace_is_matched_case_insensitively() {
        assert!(is_reserved_keyword("$bifrost-held"));
        assert!(is_reserved_keyword("$BIFROST-sent-for-ab"));
        assert!(!is_reserved_keyword("$bifrost"));
        assert!(!is_reserved_keyword("$seen"));
        assert!(!is_reserved_keyword("bifrost-held"));
    }

    /// The public flag view leaves bifrost's markers out, so the inventory
    /// hash and hydrated flags of a held Email read as its user flags only,
    /// and writing them back never trips the reserved-keyword refusal.
    #[test]
    fn public_keywords_leave_out_the_reserved_namespace() {
        let email: Email = serde_json::from_value(serde_json::json!({
            "id": "e1",
            "keywords": {"$seen": true, "$bifrost-held": true, "$bifrost-hold-ab": true}
        }))
        .unwrap();
        assert_eq!(public_keywords(&email), vec!["$seen"]);
        assert_eq!(
            super::super::inventory::flags_hash(&email),
            bifrost_types::canonical_flags_hash(["$seen"])
        );
    }

    #[test]
    fn absent_subject_policy_distinguishes_mail_edits_from_missing_inputs() {
        for (operation, error_type, skipped) in [
            (AccountOperation::UpdateFlags, "notFound", true),
            (AccountOperation::BulkMove, "notFound", true),
            (AccountOperation::SetKeyword, "notFound", true),
            (AccountOperation::DraftSend, "notFound", false),
            (AccountOperation::UpdateFlags, "blobNotFound", false),
        ] {
            let error = serde_json::from_value(serde_json::json!({"type": error_type})).unwrap();
            let outcome = classify_set_response(
                Err(crate::Error::Set(error)),
                ObjectId("message".into()),
                operation,
            );
            if skipped {
                assert!(matches!(outcome, ItemOutcome::Succeeded(success)
                    if matches!(success.output, MutationSuccess::Skipped)));
            } else {
                assert!(matches!(outcome, ItemOutcome::Failed(_)));
            }
        }
    }
}
