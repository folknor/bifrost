//! Immediate and scheduled submission workflows and commit evidence.

use bifrost_types::{CancelSendReceipt, DraftRestoration};

use super::body::{address_from_jmap, address_to_jmap, build_email_create_from_send};
use super::containers::{missing_role_mailbox, role_mailboxes};
use super::settings::{
    AuthorRule, IdentityListing, SendingIdentity, covering_identity, resolve_compose_identity,
    resolve_fixed_author_identity, sending_identities,
};
use super::{MailAccount, SubmissionAccount, checked_timestamp, to_acct_err};
use crate::email::{
    DRAFT_KEYWORD, Email, EmailGet, EmailId, EmailSet, Header, HeaderValue,
    Property as EmailProperty,
};
use crate::email_submission::{Address as SubmissionAddress, EmailSubmissionSet, UndoStatus};
use crate::identity::IdentityId as JmapIdentityId;
use crate::sync::error::{
    answer_error, finish_partial, reschedule_missing_field, reschedule_not_found,
    scheduled_requires_envelope,
};
use crate::sync::state_cache;
use bifrost_types::{
    AccountError, AccountFuture, AccountOperation, Application, CompensationOutcome, ErrorScope,
    FolderRole, ObjectId, PartialCommitBuilder, PrimaryLeg, StepEffect, StepReplay, StepTargets,
    TargetRef, TargetRole,
};
use bytes::Bytes;
use std::time::SystemTime;

pub(super) const SUBMISSION_CREATE_ID: &str = "submit0";

pub(super) fn email_targets(id: Option<&EmailId>) -> StepTargets {
    id.map_or_else(StepTargets::unknown, |id| {
        StepTargets::complete(vec![TargetRef::new(
            TargetRole::Subject,
            ErrorScope::Message {
                id: ObjectId(id.as_str().to_owned()),
            },
        )])
    })
}
fn submission_targets(id: Option<&str>) -> StepTargets {
    id.map_or_else(StepTargets::unknown, |id| {
        StepTargets::complete(vec![TargetRef::new(
            TargetRole::Subject,
            ErrorScope::Submission {
                id: ObjectId(id.to_owned()),
            },
        )])
    })
}
/// [`write_leg_error`] for the reschedule cancel and replacement-create legs.
fn reschedule_leg_error(error: crate::Error) -> (AccountError, Application) {
    write_leg_error(error, AccountOperation::RescheduleSend)
}

/// Whether an HTTP-level failure of a write leg may have landed: any wire
/// answer that is not a proven refusal. `bifrost_net::Error::proves_refusal`
/// owns which statuses prove nothing ran (a 429 throttle, for one), so a
/// throttled save or cancel is retryable rather than an uncertain write the
/// user must check. A problem document lowers only as an RFC 8620 s3.6.1
/// request-level refusal on a bare 4xx answer; a gateway 5xx stays uncertain
/// whatever its body says, and so does a generic problem body, which is no
/// more evidence than plain text. A failure this crate raised locally never
/// reached the wire.
fn wire_answer_may_have_landed(error: &crate::Error) -> bool {
    let (transport, problem) = match error {
        crate::Error::Transport(transport) => (transport, None),
        crate::Error::Problem {
            details,
            transport: Some(transport),
        } => (transport, Some(details)),
        _ => return false,
    };
    if transport.local_failure().is_some() {
        return false;
    }
    let Some(net) = transport.net() else {
        return true;
    };
    if net.proves_refusal() {
        return false;
    }
    !matches!(
        (problem, net),
        (Some(details), bifrost_net::Error::Status { code, .. })
            if details.is_request_refusal(code.as_u16())
    )
}

/// A single write leg's leaf and application under `op`: `from_leaf` (a
/// refusal is `NotApplied`; a transport drop, a wrong-method answer or
/// `serverPartialFail` is already `Uncertain`), raised to `Uncertain` for an
/// undecodable or missing result or a wire answer that may have landed
/// ([`wire_answer_may_have_landed`]), never over explicit `Unsent` evidence:
/// a refused connection must not be declared uncertain. Shared by the
/// reschedule legs and the draft-update replacement create and original
/// destroy.
///
/// Every leg here is a create, cancel or destroy whose replay is not the
/// same request, so the leaf is narrowed to non-idempotent before its
/// application is read: an operation the table calls idempotent (a draft
/// update, which is an in-place write on Graph and Gmail) must not let a
/// leg's partial answer read as a retryable, unapplied failure.
pub(super) fn write_leg_error(
    error: crate::Error,
    op: AccountOperation,
) -> (AccountError, Application) {
    let raisable = matches!(
        &error,
        crate::Error::EnvelopeDecode(_)
            | crate::Error::ResultDecode { .. }
            | crate::Error::IdUnanswered { .. }
            | crate::Error::IdContradicted { .. }
            | crate::Error::CallContradicted { .. }
            | crate::Error::CallNotFound(_)
    ) || wire_answer_may_have_landed(&error);
    let error = answer_error(op)(error)
        .into_builder()
        .idempotency_override(false)
        .try_build()
        .expect("narrowing idempotency keeps a valid JMAP write-leg error");
    let unsent = error.chain().iter().any(|cause| {
        matches!(
            cause,
            bifrost_types::Cause::Attempt(attempt)
                if attempt.transmission_state == bifrost_types::TransmissionState::Unsent
        )
    });
    let application = if raisable && !unsent {
        Application::Uncertain
    } else {
        Application::from_leaf(&error)
    };
    (error, application)
}
/// Classify a submission create that did not succeed: the mapped error and
/// whether it is a proven refusal. `listed` is the response's `createdIds`
/// entry for the submission's creation id: a refusal beside an entry there
/// (usable or malformed) is contradicted by the server's own record of a
/// create, so it is not a refusal. A user must not be told a message that
/// may be queued was refused, nor have its Email cleaned up or the send
/// retried; it is an uncertain submission the outbox checks before resending.
/// A map that is not an object names nothing under the id and leaves the
/// refusal standing.
fn submission_create_error(
    error: crate::Error,
    listed: &crate::core::response::CreatedId,
    operation: AccountOperation,
) -> (AccountError, bool) {
    if refusal_contradicted(&error, listed) {
        return (
            crate::sync::error::submission_refusal_contradicted(operation),
            false,
        );
    }
    let rejected = is_refusal(&error);
    // An omitted submission create is not a refusal: it may have landed.
    (answer_error(operation)(error), rejected)
}

fn is_refusal(error: &crate::Error) -> bool {
    match error {
        crate::Error::Set(_) => true,
        crate::Error::Method(e) => !matches!(
            e.error_type(),
            crate::core::error::MethodErrorType::ServerPartialFail
        ),
        _ => false,
    }
}

/// Whether `listed` contradicts a submission create refusal.
fn refusal_contradicted(error: &crate::Error, listed: &crate::core::response::CreatedId) -> bool {
    is_refusal(error) && listed.claims_created()
}

/// The submission an acknowledged create named, from its own answer and the
/// response's `createdIds` entry for its creation id (`submit0`). Every
/// source that names an id must name the same one, as for the submitted
/// Email (`submitted_email_id`): agreeing sources, or one alone, name it; two
/// that disagree, or a malformed or unreadable map, name nothing. Naming
/// nothing never fails the send (the submission was acknowledged), it only
/// costs the handle, so a disputed id is never handed to a consumer to
/// cancel or reschedule.
fn named_submission(
    submission: &crate::email_submission::EmailSubmission,
    listed: crate::core::response::CreatedId,
) -> Option<String> {
    use crate::core::response::CreatedId;
    let answered = submission
        .id()
        .map(crate::email_submission::EmailSubmissionId::as_str)
        .filter(|id| !id.is_empty());
    match listed {
        CreatedId::Absent => answered.map(str::to_owned),
        CreatedId::Named(id) => answered.is_none_or(|answered| answered == id).then_some(id),
        CreatedId::Malformed | CreatedId::Unattributable => None,
    }
}
/// A send whose submission did not succeed. `rejected` is a proven refusal
/// (`notCreated`, or any method error except `serverPartialFail`): the
/// primary takes `from_leaf`. Anything else - an unreadable envelope, a
/// missing or malformed submission result, `serverPartialFail` - proves
/// nothing about the submission and is raised to `Uncertain`; such a leaf is
/// built from a received response and carries no `Unsent` evidence. `email`
/// is the Email this call created, recorded as a committed `Created` step;
/// `cleanup` is how the guarded destroy a proven refusal attempts ended
/// (`discard_created_send_email`): a destroy that ran is the step's
/// compensation, and a working copy the cleanup kept is a support-only note
/// with no compensation. A copy kept because another submission names it
/// blocks replay: that submission may already be sending this message.
///
/// An Email named only by `createdIds` (`EmailLeg::Listed`) is recorded
/// like an identified create but never compensated.
///
/// The Email leg is classified once, by [`email_leg`], for both paths: an
/// identified create is a committed `Created` step (compensated on a proven
/// refusal); one answered with no usable id is a committed `Created` with
/// unknown targets. Beside a proven refusal, an unidentified or unproven
/// working copy is residual: the user can retry the send without first
/// finding a draft that may not exist. With an uncertain submission the
/// staging evidence participates in normal reconciliation.
fn failed_submission(
    error: AccountError,
    rejected: bool,
    leg: EmailLeg,
    cleanup: Option<SendCleanup>,
) -> AccountError {
    let note = |error: AccountError, what: &str, cause: &crate::Error| {
        error
            .into_builder()
            .text(bifrost_types::DiagnosticText::support_only(format!(
                "{what}: {cause}"
            )))
            .try_build()
            .expect("a diagnostic note keeps a valid send error")
    };
    if rejected {
        match &leg {
            EmailLeg::NotCreated(None) => return error,
            EmailLeg::NotCreated(Some(cause)) => {
                return note(error, "the message's Email was not created", cause);
            }
            EmailLeg::Created(_)
            | EmailLeg::Listed { .. }
            | EmailLeg::Unidentified
            | EmailLeg::Uncertain(_) => {}
        }
    }
    // The Email's answer said nothing; the record names the Email from
    // `createdIds`, and the silence stays on as support evidence.
    let error = match &leg {
        EmailLeg::Listed {
            cause: Some(cause), ..
        } => note(
            error,
            "the message's Email create was not answered; createdIds named it",
            cause,
        ),
        _ => error,
    };
    let error = match &cleanup {
        Some(SendCleanup::Kept { reason, .. }) => error
            .into_builder()
            .text(bifrost_types::DiagnosticText::support_only(*reason))
            .try_build()
            .expect("a diagnostic note keeps a valid send error"),
        _ => error,
    };
    let application = if rejected {
        Application::from_leaf(&error)
    } else {
        Application::Uncertain
    };
    let email = match &leg {
        EmailLeg::Created(id) | EmailLeg::Listed { id, .. } => Some(id),
        _ => None,
    };
    let mut record = PartialCommitBuilder::new(PrimaryLeg::new(
        StepEffect::Submitted,
        StepTargets::at_least(email_targets(email).refs),
        StepReplay::Blocking,
        application,
    ));
    match leg {
        EmailLeg::Created(email) => {
            let targets = email_targets(Some(&email));
            let replay = match &cleanup {
                Some(SendCleanup::Kept {
                    submitted_elsewhere: true,
                    ..
                }) => StepReplay::Blocking,
                _ => StepReplay::Repeatable,
            };
            let create = record.committed(StepEffect::Created, targets.clone(), replay);
            if let Some(SendCleanup::Ran(outcome)) = cleanup {
                record.compensation(StepEffect::Deleted, targets, vec![create], outcome);
            }
        }
        EmailLeg::Listed { id, .. } => {
            // Recorded as an answer-named create is, but never compensated:
            // see `EmailLeg::Listed`.
            record.committed(
                StepEffect::Created,
                email_targets(Some(&id)),
                StepReplay::Repeatable,
            );
        }
        EmailLeg::Unidentified => {
            record.committed(
                StepEffect::Created,
                StepTargets::unknown(),
                if rejected {
                    StepReplay::AuxiliaryResidual
                } else {
                    StepReplay::Blocking
                },
            );
        }
        EmailLeg::Uncertain(cause) => {
            let (cause, _) = write_leg_error(cause, AccountOperation::Send);
            record.failed_sibling(
                Some(StepEffect::Created),
                StepTargets::unknown(),
                if rejected {
                    StepReplay::AuxiliaryResidual
                } else {
                    StepReplay::Repeatable
                },
                Application::Uncertain,
                cause,
            );
        }
        EmailLeg::NotCreated(_) => {}
    }
    finish_partial(error, record)
}

/// The Email create or import of a send whose submission did not succeed.
#[derive(Debug)]
enum EmailLeg {
    /// Created, with this id, named by the create's own answer (and not
    /// disputed by `createdIds`). The only leg a refused send cleans up.
    Created(EmailId),
    /// Created, named only by the response's `createdIds` entry: the answer
    /// proved the create but named no id, or said nothing at all (`cause`:
    /// an unanswered id, a missing call, `serverPartialFail`). The record
    /// names the Email so the user can find the working copy in Drafts, but
    /// it is never destroyed: only an id the create's answer named is
    /// proof enough to delete a message on the user's behalf.
    Listed {
        id: EmailId,
        cause: Option<crate::Error>,
    },
    /// Certainly created, but answered with no usable id, or with one the
    /// `createdIds` entry disputes.
    Unidentified,
    /// Nothing proves whether it was created: the create was answered in
    /// neither map, contradicted, undecodable, or the call failed without a
    /// refusal (`serverPartialFail`, a missing response), and `createdIds`
    /// names nothing usable; or a refusal sits beside a `createdIds` entry
    /// that claims the create.
    Uncertain(crate::Error),
    /// Proven not created: `notCreated`, or a method-level refusal that RFC
    /// 8620 s3.6.2 guarantees made no change.
    NotCreated(Option<crate::Error>),
}

/// Classify an Email create or import answer for the failure path, with the
/// response's `createdIds` entry for its creation id (both send doors ask
/// for the map, RFC 8620 s3.3, and send it empty, so every entry is this
/// request's). The map is weighed as for an acknowledged send
/// (`submitted_email_id`): agreeing with the answer it changes nothing, a
/// disputed or malformed entry demotes a named create to unidentified, and
/// a usable entry names an Email the answer proved created without naming,
/// or one whose answer was silence. Beside affirmative evidence that is not
/// silence (a contradicted or undecodable answer) it names nothing.
fn email_leg(
    answer: Result<Email, crate::Error>,
    listed: crate::core::response::CreatedId,
) -> EmailLeg {
    use crate::core::response::CreatedId;
    match answer {
        Ok(email) => match (email.id().filter(|id| !id.as_str().is_empty()), listed) {
            (Some(id), CreatedId::Absent) => EmailLeg::Created(id.clone()),
            (Some(id), CreatedId::Named(listed)) if listed == id.as_str() => {
                EmailLeg::Created(id.clone())
            }
            (None, CreatedId::Named(listed)) => EmailLeg::Listed {
                id: EmailId::new(listed),
                cause: None,
            },
            _ => EmailLeg::Unidentified,
        },
        Err(error) if proves_not_created(&error) => {
            if listed.claims_created() {
                EmailLeg::Uncertain(error)
            } else {
                EmailLeg::NotCreated(Some(error))
            }
        }
        Err(error) => match listed {
            CreatedId::Named(listed) if answer_was_silent(&error) => EmailLeg::Listed {
                id: EmailId::new(listed),
                cause: Some(error),
            },
            _ => EmailLeg::Uncertain(error),
        },
    }
}

/// An Email answer that said nothing about the create, as opposed to one
/// that said something unusable: the id unanswered, the call missing, or a
/// `serverPartialFail`.
fn answer_was_silent(error: &crate::Error) -> bool {
    match error {
        crate::Error::IdUnanswered { .. } | crate::Error::CallNotFound(_) => true,
        crate::Error::Method(e) => matches!(
            e.error_type(),
            crate::core::error::MethodErrorType::ServerPartialFail
        ),
        _ => false,
    }
}

/// A per-item `Set` refusal, or a method-level error other than
/// `serverPartialFail`, which RFC 8620 s3.6.2 guarantees made no change.
fn proves_not_created(error: &crate::Error) -> bool {
    match error {
        crate::Error::Set(_) => true,
        crate::Error::Method(e) => !matches!(
            e.error_type(),
            crate::core::error::MethodErrorType::ServerPartialFail
        ),
        _ => false,
    }
}

impl EmailLeg {
    /// The same leg with a created id rewritten as the consumer addresses it.
    fn public(self, public: impl Fn(&str) -> String) -> Self {
        match self {
            Self::Created(id) => Self::Created(EmailId::new(public(id.as_str()))),
            Self::Listed { id, cause } => Self::Listed {
                id: EmailId::new(public(id.as_str())),
                cause,
            },
            other => other,
        }
    }
}
/// A lone `Uncertain` submission over `subject` (the caller's draft for
/// `draft_send`, unknown when the envelope was unreadable). Same raise as
/// `failed_submission`, with no committed step.
fn uncertain_submission(error: AccountError, subject: Option<&EmailId>) -> AccountError {
    let record = PartialCommitBuilder::new(PrimaryLeg::new(
        StepEffect::Submitted,
        StepTargets::at_least(email_targets(subject).refs),
        StepReplay::Blocking,
        Application::Uncertain,
    ));
    finish_partial(error, record)
}
/// The submission was acknowledged but the server contradicted itself about
/// which Email it submitted ([`SubmittedEmail::Contradicted`]). The
/// submission certainly happened and is a committed `Blocking` step, so the
/// result stays check-before-resend rather than the extraction leaf's
/// terminal barrier. `created` records the Email create as committed with
/// unknown targets (neither disputed id is safe to publish) only when the
/// create's own answer proved it; beside a refused create no Email step is
/// recorded, since that would assert what the response refused.
fn acknowledged_send_error(
    error: AccountError,
    created: bool,
    submission: Option<&str>,
) -> AccountError {
    let mut record = PartialCommitBuilder::new(PrimaryLeg::effectless(StepTargets::unknown()));
    if created {
        record.committed(
            StepEffect::Created,
            StepTargets::unknown(),
            StepReplay::Blocking,
        );
    }
    record.committed(
        StepEffect::Submitted,
        submission_targets(submission),
        StepReplay::Blocking,
    );
    finish_partial(error, record)
}
/// Map a whole-request failure at a send boundary. An evidence-less custom
/// transport failure is stamped `InFlight` (a single-leg leaf that already
/// reconciles). An unreadable envelope or an ambiguous HTTP 5xx records an
/// uncertain submission over `subject`. The outbox observes before retrying
/// a possible acceptance and can retry a proven refusal without that check.
fn send_boundary_error(
    op: AccountOperation,
    subject: Option<EmailId>,
) -> impl FnOnce(crate::Error) -> AccountError {
    move |error| {
        let unreadable = matches!(
            error,
            crate::Error::EnvelopeDecode(_) | crate::Error::ResultDecode { .. }
        );
        let status = submission_http_status(&error)
            .filter(|status| (500..600).contains(status) && wire_answer_may_have_landed(&error));
        let ctx = crate::sync::error::JmapErrorContext::send(op);
        let error = crate::sync::error::into_account_error(error, ctx);
        if unreadable
            || status.is_some()
                && Application::from_http_submission(&error, status) == Application::Uncertain
        {
            uncertain_submission(error, subject.as_ref())
        } else {
            error
        }
    }
}

fn submission_http_status(error: &crate::Error) -> Option<u16> {
    let transport = match error {
        crate::Error::Transport(transport)
        | crate::Error::Problem {
            transport: Some(transport),
            ..
        } => transport,
        _ => return None,
    };
    crate::sync::error::status_from_net(transport.net())
}

pub(super) fn require_created_email_id(
    email: &Email,
    op: AccountOperation,
) -> Result<EmailId, AccountError> {
    crate::sync::error::require_created_id(
        email.id().map(EmailId::as_str),
        op,
        "Email/set or Email/import",
    )
    .map(EmailId::new)
}

/// What a send asked the server to do to its Email once the submission
/// succeeded (RFC 8621 s7.5 `onSuccessUpdateEmail`). `onSuccessDestroyEmail`
/// is never asked for: it runs on acceptance, and a send the server still
/// reports pending could then be cancelled with nothing left to give back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnSuccess {
    /// Move it into Sent and drop Drafts and `$draft`.
    File,
    /// Nothing: a send that declined its Sent copy keeps its Email held until
    /// the send resolves (`held_send`), so it can be cancelled and
    /// rescheduled. No implicit `Email/set` is asked for or read.
    Hold,
}

/// How the implicit `Email/set` answered for the send's Email.
#[derive(Debug)]
enum ImplicitOutcome {
    Applied,
    Missing(crate::Error),
    /// Proven not applied: the id is in `notUpdated`, or the implicit call
    /// failed with a method-level error other than
    /// `serverPartialFail`, which RFC 8620 s3.6.2 guarantees made no change.
    Refused(crate::Error),
    /// Nothing proves either way: the implicit response is absent (RFC 8621
    /// s7.5 requires it after a successful submission carrying onSuccess
    /// arguments), undecodable, under another method name, a
    /// `serverPartialFail`, or silent about the id.
    Unknown(crate::Error),
}

/// An `Email/set` oldState -> newState transition.
type EmailStateTransition = (
    crate::core::id::ObjectState<Email>,
    crate::core::id::ObjectState<Email>,
);

/// Read the implicit `Email/set` RFC 8621 s7.5 appends under the submission
/// call id: the implicit slot the submission's `onSuccess*` action stamped on
/// its handle. A filing answered more than once is `CallContradicted`, which
/// reads as an unknown outcome, never as applied or refused. Returns its
/// oldState -> newState transition and the outcome for `email`, the native
/// id the server keys its answer by, never a foreign-encoded id.
fn take_implicit_email_set(
    response: &mut crate::core::response::Response,
    handle: &crate::core::request::CallHandle<EmailSubmissionSet>,
    email: &EmailId,
    on_success: OnSuccess,
) -> (Option<EmailStateTransition>, ImplicitOutcome) {
    let mut result = match response.get_method::<EmailSet>(handle) {
        Ok(result) => result,
        Err(error) => return (None, implicit_method_failure(error)),
    };
    let state = state_cache::set_transition(result.old_state(), result.new_state());
    let answer = match on_success {
        OnSuccess::File => result.updated(email).map(drop),
        // Never reached: no implicit Email/set is read for a held send,
        // since it asked for none.
        OnSuccess::Hold => Ok(()),
    };
    let outcome = match answer {
        Ok(()) => ImplicitOutcome::Applied,
        Err(error @ (crate::Error::IdUnanswered { .. } | crate::Error::IdContradicted { .. })) => {
            ImplicitOutcome::Unknown(error)
        }
        Err(crate::Error::Set(error))
            if error.error_type() == &crate::core::set::SetErrorType::NotFound =>
        {
            ImplicitOutcome::Missing(crate::Error::Set(error))
        }
        Err(error) => ImplicitOutcome::Refused(error),
    };
    (state, outcome)
}

/// The implicit `Email/set` failed as a whole method: a method-level error
/// other than `serverPartialFail` proves no change (RFC 8620 s3.6.2);
/// anything else proves nothing.
fn implicit_method_failure(error: crate::Error) -> ImplicitOutcome {
    if proves_not_created(&error) {
        ImplicitOutcome::Refused(error)
    } else {
        ImplicitOutcome::Unknown(error)
    }
}

/// [`take_implicit_email_set`] for a send whose submitted Email has no
/// usable id. The transition is still observed, so the cache does not
/// miss the server's own write; a method-level refusal still proves nothing
/// was filed, but a per-item answer cannot be attributed, so a method that
/// answered is an unknown outcome.
fn take_unattributed_implicit(
    response: &mut crate::core::response::Response,
    handle: &crate::core::request::CallHandle<EmailSubmissionSet>,
) -> (Option<EmailStateTransition>, ImplicitOutcome) {
    match response.get_method::<EmailSet>(handle) {
        Ok(result) => (
            state_cache::set_transition(result.old_state(), result.new_state()),
            ImplicitOutcome::Unknown(crate::Error::IdUnanswered {
                id: "the submitted Email, whose id is unknown".to_owned(),
                context: result.answer_context,
            }),
        ),
        Err(error) => (None, implicit_method_failure(error)),
    }
}

/// What the Email create's (or import's) own answer proved.
enum CreateEvidence {
    /// Created, under this id.
    Named(EmailId),
    /// A correlated `created` row with no usable id: the Email exists, its id
    /// is unknown.
    Unnamed,
    /// Proven not created (`notCreated`, or a method-level refusal).
    Refused(AccountError),
    /// Nothing readable either way.
    Unknown,
}

impl CreateEvidence {
    /// Read the create's answer: `Ok` is the method's answer (its per-item
    /// result for the creation id), `Err` the whole method's failure.
    fn read(
        answer: Result<Result<Email, crate::Error>, crate::Error>,
        op: AccountOperation,
    ) -> Self {
        match answer {
            Ok(Ok(email)) => match require_created_email_id(&email, op) {
                Ok(id) => Self::Named(id),
                Err(_) => Self::Unnamed,
            },
            Ok(Err(error)) if proves_not_created(&error) => Self::Refused(answer_error(op)(error)),
            Err(error) if proves_not_created(&error) => Self::Refused(to_acct_err(op)(error)),
            Ok(Err(_)) | Err(_) => Self::Unknown,
        }
    }
}

/// The Email an acknowledged submission submitted, from three sources: the
/// create's own answer, the response's `createdIds` entry for the create's
/// creation id (RFC 8620 s3.4; the send asks for the map), and the
/// submission's echoed `emailId` (same account, native). Every source that
/// names an id must name the same one. A refused create beside any source
/// naming an Email, a malformed `createdIds` entry, or two ids that disagree,
/// is a contradiction and identifies nothing: a consumer must not be handed
/// an Email target nobody can vouch for. `created` on a contradiction is
/// whether the create's own answer proved an Email exists.
///
/// A create the server did not refuse, with no source naming an id, is
/// `Unidentified`: the acknowledged submission referenced the create by its
/// creation id, which resolves only once the Email exists, so the Email was
/// created and the message went out; only its id is unknown.
fn submitted_email_id(
    created: CreateEvidence,
    listed: crate::core::response::CreatedId,
    submission: &crate::email_submission::EmailSubmission,
    op: AccountOperation,
) -> SubmittedEmail {
    use crate::core::response::CreatedId;
    let contradicted = |created| SubmittedEmail::Contradicted {
        error: crate::sync::error::submitted_email_contradicted(op),
        created,
    };
    let echo = submission
        .email_id()
        .filter(|id| !id.as_str().is_empty())
        .map(|id| EmailId::new(id.as_str()));
    let listed = match listed {
        CreatedId::Absent => None,
        CreatedId::Named(id) => Some(EmailId::new(id)),
        CreatedId::Malformed | CreatedId::Unattributable => {
            return contradicted(matches!(
                created,
                CreateEvidence::Named(_) | CreateEvidence::Unnamed
            ));
        }
    };
    let (answered, proved) = match created {
        CreateEvidence::Refused(error) => {
            return if listed.is_some() || echo.is_some() {
                contradicted(false)
            } else {
                SubmittedEmail::Contradicted {
                    error,
                    created: false,
                }
            };
        }
        CreateEvidence::Named(id) => (Some(id), true),
        CreateEvidence::Unnamed => (None, true),
        CreateEvidence::Unknown => (None, false),
    };
    let mut named = [answered, listed, echo].into_iter().flatten();
    let Some(first) = named.next() else {
        return SubmittedEmail::Unidentified;
    };
    if named.any(|other| other.as_str() != first.as_str()) {
        return contradicted(proved);
    }
    SubmittedEmail::Identified(first)
}

/// Which Email an acknowledged submission submitted.
enum SubmittedEmail {
    /// The create's answer or the submission's echo names it.
    Identified(EmailId),
    /// Created and submitted, but the server named it nowhere.
    Unidentified,
    /// The answers disagree, or a refused create sits beside an acknowledged
    /// submission that referenced it. `created` is whether the create's own
    /// answer proved an Email exists.
    Contradicted { error: AccountError, created: bool },
}

/// The correlation token of an acknowledged send whose Email the server never
/// named: the owner-qualified EmailSubmission id when the server named one
/// ([`named_submission`]), else a token minted here. The prefixes keep both
/// apart from the bare Email-id tokens [`submitted_email_ref`] issues, which
/// always hold the owner codec's separator.
fn unidentified_token(
    handle: Option<&str>,
    public: impl Fn(&str) -> String,
) -> bifrost_types::CorrelationToken {
    match handle {
        Some(id) => bifrost_types::CorrelationToken(format!("jmap-submission:{}", public(id))),
        None => local_token(),
    }
}

/// A token minted for a send nothing on the server names: 128 random bits.
/// The send was accepted, so a failing entropy source must not turn it into
/// an error inviting a duplicate; the fallback (clock and a process counter)
/// is unique within this process only, in its own format so it never claims
/// more.
fn local_token() -> bifrost_types::CorrelationToken {
    let mut bytes = [0_u8; 16];
    let token = match getrandom::fill(&mut bytes) {
        Ok(()) => format!(
            "jmap-local:{}",
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        ),
        Err(_) => {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            format!("jmap-local-process:{nanos:x}-{count:x}")
        }
    };
    bifrost_types::CorrelationToken(token)
}

/// The receipt id of an immediate JMAP send that keeps its Sent copy: the
/// submitted Email, unless the server answered the implicit `Email/set` for
/// it `notFound`, in which case the id names nothing and is only a
/// correlation token. An unconfirmed outcome stays `Message`: the Email may
/// still be there, and the id is what a consumer looks it up by. Where a
/// surviving Email sits (Sent, or Drafts after a refused move) is
/// `SentCopy`'s report.
fn submitted_email_ref(
    outcome: &ImplicitOutcome,
    public_id: &ObjectId,
) -> bifrost_types::SubmissionRef {
    use bifrost_types::{CorrelationToken, SubmissionRef};
    if matches!(outcome, ImplicitOutcome::Missing(_)) {
        SubmissionRef::Correlation(CorrelationToken(public_id.0.clone()))
    } else {
        SubmissionRef::Message(public_id.clone())
    }
}

/// The receipt id of a scheduled JMAP send whose submission create the
/// server correlated and acknowledged: its handle ([`named_submission`]:
/// the create's answer or the `createdIds` entry), or, when neither names a
/// usable id or they disagree, `ScheduledUnidentified` over the submitted
/// Email's id, or over a token minted here when the Email is unnamed too.
///
/// An acknowledged create is a queued send. Reporting it as an error would
/// read as a failed send and invite a duplicate, and would drop the Sent
/// copy and staging outcome the receipt carries; an enterprise user expects
/// to see the message as scheduled, and only loses the handle to cancel it
/// through this receipt.
fn scheduled_ref(
    handle: Option<&str>,
    email: Option<&ObjectId>,
    public: impl Fn(&str) -> String,
) -> bifrost_types::SubmissionRef {
    match handle {
        Some(id) => {
            bifrost_types::SubmissionRef::Scheduled(bifrost_types::ScheduledSendHandle(public(id)))
        }
        None => bifrost_types::SubmissionRef::ScheduledUnidentified(
            email.map_or_else(local_token, |email| {
                bifrost_types::CorrelationToken(email.0.clone())
            }),
        ),
    }
}

/// The `SentCopy` a JMAP send reports from its implicit `Email/set`, and the
/// submitted Email when that step was refused or not confirmed.
/// `public_id` is the email id as the consumer addresses it (foreign-encoded
/// for a send-as through a foreign account). An explicit `notFound` is
/// absence evidence and names nothing.
///
/// `public_id` is `None` when the server named the Email nowhere. The
/// staging record then still carries its warning with no target, so the
/// user learns a working copy may remain in Drafts. `Filed` is built only
/// from an `Applied` answer attributed to a known id; an `Applied` with no
/// id (which [`take_unattributed_implicit`] never yields) is read as
/// unconfirmed rather than claimed as a filing.
fn implicit_sent_copy(
    outcome: ImplicitOutcome,
    on_success: OnSuccess,
    public_id: Option<ObjectId>,
    scheduled: bool,
) -> (bifrost_types::SentCopy, Option<bifrost_types::StagingEmail>) {
    use bifrost_types::{SentCopy, SentCopyNotFiled, StagingAction, StagingEmail, StagingOutcome};
    // A scheduled message has not gone out yet; telling the user it was
    // sent would be false until its release time.
    let done = if scheduled { "scheduled" } else { "sent" };
    let warning = |error: &crate::Error, what: &str| {
        bifrost_types::Warning::user_safe(
            bifrost_types::WarningKind::OperatorAttentionNeeded,
            format!("Message {done}, but {what}."),
        )
        .with_protocol_detail(bifrost_types::DiagnosticText::support_only(
            error.to_string(),
        ))
    };
    let outcome = match (outcome, &public_id) {
        (ImplicitOutcome::Applied, None) => ImplicitOutcome::Unknown(crate::Error::IdUnanswered {
            id: "the submitted Email, whose id is unknown".to_owned(),
            context: crate::core::answer::AnswerContext {
                method: "Email/set",
                guarded: false,
                write: true,
            },
        }),
        (outcome, _) => outcome,
    };
    // An enterprise user expects a sent message never to sit unseen in
    // Drafts looking unsent, so every survivor is named on the receipt.
    let staging = |action, outcome, detail| {
        Some(StagingEmail::new(
            public_id.clone(),
            action,
            outcome,
            detail,
        ))
    };
    match (on_success, outcome) {
        (OnSuccess::File, ImplicitOutcome::Applied) => (
            SentCopy::Filed {
                id: public_id.clone(),
            },
            None,
        ),
        (OnSuccess::File, ImplicitOutcome::Refused(error)) => {
            let detail = warning(
                &error,
                "the server refused to move it to Sent; it may remain in Drafts",
            );
            (
                SentCopy::NotFiled {
                    reason: SentCopyNotFiled::MoveRefused,
                    detail: Some(detail.clone()),
                },
                staging(StagingAction::FileToSent, StagingOutcome::Refused, detail),
            )
        }
        // A user needs to know why Sent has no copy without being sent to
        // look for a draft that the server has confirmed is gone.
        (OnSuccess::File, ImplicitOutcome::Missing(error)) => (
            SentCopy::NotFiled {
                reason: SentCopyNotFiled::MoveRefused,
                detail: Some(warning(
                    &error,
                    "the message was gone when the server tried to file it in Sent",
                )),
            },
            None,
        ),
        (OnSuccess::File, ImplicitOutcome::Unknown(error)) => {
            let detail = warning(
                &error,
                "the server did not confirm moving it to Sent; it may remain in Drafts",
            );
            (
                SentCopy::Uncertain {
                    detail: detail.clone(),
                },
                staging(
                    StagingAction::FileToSent,
                    StagingOutcome::Unconfirmed,
                    detail,
                ),
            )
        }
        // The held Email is the send's own payload, not a leftover: no Sent
        // copy was asked for. `declined` reports what becomes of it.
        (OnSuccess::Hold, _) => (SentCopy::NotRequested, None),
    }
}

pub(crate) fn send_message(
    mail: SubmissionAccount,
    max_delayed_send: usize,
    foreign: Option<ForeignSubmission>,
    personal_hints: Vec<String>,
    mut request: bifrost_types::SendRequest,
) -> AccountFuture<Result<bifrost_types::SendReceipt, AccountError>> {
    let email_states = mail.email_states.clone();

    Box::pin(async move {
        let submission_account = mail;
        let mail = submission_account
            .view::<crate::core::capability::Mail>()
            .map_err(to_acct_err(AccountOperation::Send))?;

        // Consumer Email ids follow the sending account. Wire callbacks
        // and cleanup continue to use the server's native ids.
        let public = |native: &str| mail.public_id(native);
        request.validate_recipients(bifrost_types::Protocol::Jmap)?;
        // Refuse an out-of-range origination date before any wire contact;
        // the body build resolves the same instant into `sentAt`.
        request.resolve_origination_date(bifrost_types::Protocol::Jmap)?;
        // Likewise a malformed caller Message-ID; the body build writes it.
        bifrost_types::message_id::validate_message_id(
            request.message_id.as_deref(),
            bifrost_types::Protocol::Jmap,
            bifrost_types::AccountOperation::Send,
        )?;
        let scheduled = request.scheduled;
        if let Some(at) = scheduled {
            // A scheduled request on a relay with no delay window
            // (`maxDelayedSend == 0`, the `scheduled_send` flag false) is
            // unsupported, not malformed - mirror the cross-provider
            // contract (gmail/imap surface `Unsupported(Send)` too).
            if max_delayed_send == 0 {
                return Err(crate::sync::error::unsupported_error(
                    AccountOperation::Send,
                    None,
                    bifrost_types::UnsupportedReason::ScheduledSendUnavailable,
                    "JMAP relay advertises no scheduled-send window",
                ));
            }
            // The window source is the server's maxDelayedSend seconds.
            let window = std::time::Duration::from_secs(max_delayed_send as u64);
            bifrost_types::validate_scheduled(at, Some(window))?;
        }
        let hold_until = scheduled
            .map(|at| checked_timestamp(at, AccountOperation::Send).map(|at| at.to_string()))
            .transpose()?;
        // RFC 8621 section 7 makes identityId a required EmailSubmission
        // property, so every send resolves one, and the From it submits
        // with, from a single Identity/get of the submission account, once
        // the request has passed every local check.
        // A selected identity must name the sending account; one that does
        // not is refused before any read, including the delegate lookup
        // below, whose failure would otherwise mask the local refusal.
        let selected = request
            .identity
            .as_ref()
            .map(|id| super::settings::selected_identity_native(&mail, id, AccountOperation::Send))
            .transpose()?;
        let personal_hints = personal_hints
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let (rule, hints, sender): (_, &[&str], _) = match foreign {
            // The shared mailbox is the author; no delegate is named.
            Some(foreign) if matches!(foreign.mode, bifrost_types::SendAs::As(_)) => {
                (AuthorRule::Force, &[], None)
            }
            // The authenticated user's own address is the delegate (Sender),
            // never a hint for the shared mailbox's identity.
            Some(foreign) => (
                AuthorRule::Keep,
                &[],
                Some(on_behalf_delegate(foreign).await?),
            ),
            None => (AuthorRule::Keep, &personal_hints, None),
        };
        let listing = sending_identities(&mail, AccountOperation::Send, selected).await?;
        let (identity, from) =
            resolve_compose_identity(&listing, selected, request.from.take(), rule, hints)
                .map_err(|detail| {
                    crate::sync::error::unsupported_error(
                        AccountOperation::Send,
                        None,
                        bifrost_types::UnsupportedReason::IdentitySelection,
                        detail,
                    )
                })?;
        request.from = Some(from);
        // Every send carries an explicit envelope, so dedupe RCPT TO the way
        // a server-derived envelope would: one recipient named in To and Bcc
        // receives one copy.
        let mut seen_recipients = std::collections::HashSet::new();
        let envelope_recipients = request
            .to
            .iter()
            .chain(&request.cc)
            .chain(&request.bcc)
            .filter(|address| seen_recipients.insert(address.address.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        // From is always resolved above, so a scheduled send with neither
        // From nor identity uses the account's default identity: an Outlook
        // user scheduling from their own mailbox expects it to send as them.
        // The envelope deliberately follows From, `OnBehalfOf` included, so
        // a shared-mailbox send bounces to the mailbox. A caller-supplied
        // From has always produced this explicit envelope; a From filled in
        // here is the identity's own address, the same reverse path the
        // server would derive, so filling it costs no server fallback.
        let envelope_from = request.from.clone();
        // One batched Mailbox/get for both roles: `fetch_mailboxes` is an
        // uncached full listing, so resolving Drafts and Sent separately
        // would double the wire cost of the hottest write path.
        let mut roles = role_mailboxes(
            &mail,
            &[FolderRole::Drafts, FolderRole::Sent],
            AccountOperation::Send,
        )
        .await?;
        let draft_mailbox = roles
            .remove(&FolderRole::Drafts)
            .ok_or_else(|| missing_role_mailbox(AccountOperation::Send))?;
        let sent_mailbox = if request.save_to_sent == Some(false) {
            None
        } else {
            Some(
                roles
                    .remove(&FolderRole::Sent)
                    .ok_or_else(|| missing_role_mailbox(AccountOperation::Send))?,
            )
        };

        // A send that declines its Sent copy keeps its Email held until the
        // send resolves, so the user can still stop it or move its time
        // (`held_send`): created held from the start, with a Message-ID the
        // hold's digest binds to, the caller's or one minted here, so a
        // submission whose answer is lost still leaves a marked payload,
        // never an ordinary draft backing a live send.
        let hold = sent_mailbox.is_none().then(|| {
            let from = request.from.as_ref().expect("From resolved above");
            let minted = || bifrost_mime::generate_message_id(&[from]);
            request.message_id.clone().unwrap_or_else(minted)
        });
        request.message_id = hold.clone().or(request.message_id);
        let mut create =
            build_email_create_from_send(&mail, request, draft_mailbox.clone()).await?;
        if let Some(message_id) = hold.as_deref() {
            create.keywords(super::held_send::hold_keywords(message_id, &draft_mailbox));
        }
        if let Some(sender) = sender {
            create.sender([address_to_jmap(sender)]);
        }
        let mut email_set = EmailSet::new();
        let email_create_id = email_set.create_item(create);

        let mut submission_set = EmailSubmissionSet::new();
        {
            let submit = submission_set.create_with_id(SUBMISSION_CREATE_ID);
            submit.identity_id(identity);
            if let Some(from) = envelope_from.as_ref()
                && !envelope_recipients.is_empty()
            {
                // RFC 8621 carries SMTP FUTURERELEASE params on the
                // envelope mailFrom address. `holduntil` is the
                // absolute-time form matching our `SystemTime`.
                let mut mail_from = submission_address_from_compose(from);
                if let Some(at) = hold_until {
                    mail_from = mail_from.with_parameter("holduntil", Some(at));
                }
                submit.envelope(
                    mail_from,
                    envelope_recipients
                        .iter()
                        .map(submission_address_from_compose),
                );
            }
        }

        let on_success = if let Some(sent) = sent_mailbox.as_ref() {
            submission_set
                .on_success_update_email(SUBMISSION_CREATE_ID)
                .submitted_to_sent(sent, Some(&draft_mailbox));
            OnSuccess::File
        } else {
            OnSuccess::Hold
        };

        // Each Email response is observed from its own oldState, so a
        // concurrent edit cannot be blessed by an unrelated send.
        let mut batch = mail.build();
        // An empty `createdIds` asks the server to return the map (RFC 8620
        // s3.3): a third source for the created Email's id when its create
        // answer names none (`submitted_email_id`).
        batch.created_ids = Some(std::collections::HashMap::new());
        let email_handle = batch
            .call(email_set)
            .map_err(to_acct_err(AccountOperation::Send))?;
        submission_set
            .create_with_id(SUBMISSION_CREATE_ID)
            .email_id_creation_ref(email_create_id.clone());
        let submission_handle = batch
            .call_as(submission_set)
            .map_err(to_acct_err(AccountOperation::Send))?;

        let mut response = batch
            .send()
            .await
            .map_err(send_boundary_error(AccountOperation::Send, None))?;

        // Inspect the submission outcome before extracting the preceding
        // Email create. A malformed Email result must not hide that the
        // submission create was acknowledged and may already be live.
        let listed_submission = response.created_id(SUBMISSION_CREATE_ID);
        let mut submission_state = None;
        let submission_result = response
            .get(&submission_handle)
            .and_then(|mut result| {
                submission_state = result.new_state().cloned();
                result.created(SUBMISSION_CREATE_ID)
            })
            .map_err(|error| {
                submission_create_error(error, &listed_submission, AccountOperation::Send)
            });
        let email_result = response.get(&email_handle).map(|result| {
            let new_state = state_cache::set_transition(result.old_state(), result.new_state());
            (result, new_state)
        });
        // The state right after this request's own create: the only state
        // that proves nobody touched the Email since it was made.
        let created_state = email_result
            .as_ref()
            .ok()
            .and_then(|(result, _)| result.new_state().cloned());

        if let Ok((_, transition)) = email_result.as_ref() {
            email_states.observe_set(transition.clone()).await;
        }
        let submission = match submission_result {
            Ok(submission) => submission,
            Err((error, rejected)) => {
                let leg = email_leg(
                    email_result.and_then(|(mut result, _)| result.created(&email_create_id)),
                    response.created_id(&email_create_id),
                );
                // The Email is destroyed only on a proven refusal, and only
                // when this call created it.
                let cleanup = match (&leg, rejected) {
                    (EmailLeg::Created(email), true) => Some(
                        discard_created_send_email(
                            &mail,
                            &submission_account,
                            email,
                            created_state.as_ref(),
                        )
                        .await,
                    ),
                    _ => None,
                };
                return Err(failed_submission(
                    error,
                    rejected,
                    leg.public(public),
                    cleanup,
                ));
            }
        };

        let created = CreateEvidence::read(
            email_result.map(|(mut result, _)| result.created(&email_create_id)),
            AccountOperation::Send,
        );
        let email_result = submitted_email_id(
            created,
            response.created_id(&email_create_id),
            &submission,
            AccountOperation::Send,
        );
        let handle = named_submission(&submission, listed_submission);
        // RFC 8621 appends the implicit Email/set result under the
        // submission call id. Its state follows the initial Email create,
        // and is observed as a separate oldState -> newState transition.
        // A concurrent change between the calls must remain unobserved.
        // Its per-item answer for the created Email decides the Sent copy.
        let (implicit_email_state, implicit) = match &email_result {
            // A held send asked for no implicit Email/set.
            _ if on_success == OnSuccess::Hold => (None, ImplicitOutcome::Applied),
            SubmittedEmail::Identified(email_id) => {
                take_implicit_email_set(&mut response, &submission_handle, email_id, on_success)
            }
            _ => take_unattributed_implicit(&mut response, &submission_handle),
        };
        email_states.observe_set(implicit_email_state).await;

        let email_id = match email_result {
            SubmittedEmail::Identified(email_id) => email_id,
            SubmittedEmail::Unidentified => {
                let receipt = unidentified_receipt(
                    handle.as_deref(),
                    implicit,
                    on_success,
                    scheduled.is_some(),
                    public,
                );
                return Ok(if on_success == OnSuccess::Hold && scheduled.is_none() {
                    receipt.with_staging(still_held(None))
                } else {
                    receipt
                });
            }
            SubmittedEmail::Contradicted { error, created } => {
                let public_submission = handle.as_deref().map(public);
                return Err(acknowledged_send_error(
                    error,
                    created,
                    public_submission.as_deref(),
                ));
            }
        };
        let public_email_id = EmailId::new(public(email_id.as_str()));
        let public_object = ObjectId(public_email_id.as_str().to_owned());
        // A scheduled send returns its EmailSubmission id for
        // cancel/reschedule (scheduled send-as is refused upstream, so this
        // arm is primary-only). An immediate send returns the Email.
        let scheduled_id = scheduled
            .is_some()
            .then(|| scheduled_ref(handle.as_deref(), Some(&public_object), public));

        if on_success == OnSuccess::Hold {
            let disposed = super::declined::Accepted {
                mail: &mail,
                owner: &submission_account,
                email: &email_id,
                drafts: &draft_mailbox,
                submission: handle
                    .map(crate::email_submission::EmailSubmissionId::new)
                    .as_ref(),
                own: true,
                status: submission.undo_status().copied(),
                created_at: submission_state.as_ref(),
                may_be_unheld: false,
                held_at: created_state.as_ref(),
            }
            .settle()
            .await;
            return Ok(match scheduled_id {
                Some(id) => declined_schedule_receipt(id, disposed, public_object),
                None => declined_receipt(disposed, public_object),
            });
        }
        let id = scheduled_id.unwrap_or_else(|| submitted_email_ref(&implicit, &public_object));
        let (sent_copy, staging) = implicit_sent_copy(
            implicit,
            on_success,
            Some(public_object),
            scheduled.is_some(),
        );
        // deliveryStatus is asynchronous delivery evidence, not the SMTP
        // acceptance transcript for this submission. Even delivered=no can
        // describe a later bounce after acceptance. An Outlook user must not
        // be invited to resend an accepted message from that evidence; leave
        // recipients_not_accepted empty rather than reinterpret delivery as
        // submission refusal. This applies to scheduled submissions too.
        Ok(receipt(id, sent_copy, staging))
    })
}

/// The receipt of an acknowledged send whose Email the server named nowhere
/// ([`SubmittedEmail::Unidentified`]). The submission was accepted, so the
/// message went out (or is queued): an enterprise user expects to see it
/// sent or scheduled, not a failure inviting a duplicate. An immediate send
/// is `Correlation` over [`unidentified_token`]; a scheduled one keeps its
/// handle when the submission was named, else `ScheduledUnidentified` over a
/// minted token. The Sent copy is what the implicit `Email/set` proves with
/// no id to attribute its answer to, and the staging record keeps its
/// warning with no target.
fn unidentified_receipt(
    handle: Option<&str>,
    implicit: ImplicitOutcome,
    on_success: OnSuccess,
    scheduled: bool,
    public: impl Fn(&str) -> String,
) -> bifrost_types::SendReceipt {
    let id = if scheduled {
        scheduled_ref(handle, None, public)
    } else {
        bifrost_types::SubmissionRef::Correlation(unidentified_token(handle, public))
    };
    let (sent_copy, staging) = implicit_sent_copy(implicit, on_success, None, scheduled);
    receipt(id, sent_copy, staging)
}

fn receipt(
    id: bifrost_types::SubmissionRef,
    sent_copy: bifrost_types::SentCopy,
    staging: Option<bifrost_types::StagingEmail>,
) -> bifrost_types::SendReceipt {
    let receipt = bifrost_types::SendReceipt::new(id, sent_copy);
    match staging {
        Some(staging) => receipt.with_staging(staging),
        None => receipt,
    }
}

pub(crate) fn send_raw_message(
    mail: SubmissionAccount,
    raw: Bytes,
    save_to_sent: Option<bool>,
    personal_hints: Vec<String>,
) -> AccountFuture<Result<bifrost_types::SendReceipt, AccountError>> {
    let email_states = mail.email_states.clone();

    Box::pin(async move {
        let submission_account = mail;
        let mail = submission_account
            .view::<crate::core::capability::Mail>()
            .map_err(to_acct_err(AccountOperation::Send))?;

        let headers = raw_header_block(&raw);
        // A read receipt (RFC 8098) is declared by its top-level
        // `multipart/report; report-type=disposition-notification`, and
        // section 3 asks its reverse path to be null so a receipt never
        // bounces back to a sender who did not ask for mail. Its envelope is
        // therefore explicit: an empty mailFrom (RFC 8621 section 7 lets a
        // server allow it; one that does not refuses the submission, which
        // is reported rather than sent with a non-null path) and RCPT TO
        // from the message's own recipients. Any other message keeps the
        // server-derived envelope. The rule, refusals included, is the one
        // IMAP submits by, owned by bifrost-mime.
        let receipt_recipients = headers.read_receipt_recipients().map_err(|detail| {
            crate::sync::error::request_malformed(AccountOperation::Send, detail)
        })?;
        // RFC 8621 section 7 requires identityId here too. The bytes are the
        // caller's and are never rewritten, so the identity follows the
        // message's own From: the one covering every author, else the one
        // covering its single Sender, else the account default, leaving the
        // server to judge an unlisted alias.
        let listing = sending_identities(&mail, AccountOperation::Send, None).await?;
        let authors = header_addresses(&headers, "from");
        let sender = header_addresses(&headers, "sender")
            .filter(|sender| sender.len() == 1)
            .and_then(|mut sender| sender.pop());
        let hints = personal_hints
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let identity =
            resolve_fixed_author_identity(&listing, authors.as_deref(), sender.as_deref(), &hints)
                .map_err(|detail| {
                    crate::sync::error::unsupported_error(
                        AccountOperation::Send,
                        None,
                        bifrost_types::UnsupportedReason::IdentitySelection,
                        detail,
                    )
                })?;

        // JMAP has no raw-bytes send. The pre-assembled RFC 5322 / RFC 8098
        // octets are uploaded as a blob, imported into Drafts via
        // `Email/import`, then submitted via `EmailSubmission/set`. Except
        // for a read receipt (above), the submission omits an explicit
        // envelope, so the server derives MAIL FROM / RCPT TO from the
        // message's own header fields (RFC 8621 section 7).
        // One batched Mailbox/get for both roles (see send_message).
        let mut roles = role_mailboxes(
            &mail,
            &[FolderRole::Drafts, FolderRole::Sent],
            AccountOperation::Send,
        )
        .await?;
        let draft_mailbox = roles
            .remove(&FolderRole::Drafts)
            .ok_or_else(|| missing_role_mailbox(AccountOperation::Send))?;
        let sent_mailbox = if save_to_sent == Some(false) {
            None
        } else {
            Some(
                roles
                    .remove(&FolderRole::Sent)
                    .ok_or_else(|| missing_role_mailbox(AccountOperation::Send))?,
            )
        };

        let blob = mail
            .upload(raw.to_vec(), Some("message/rfc822"))
            .await
            .map_err(to_acct_err(AccountOperation::Send))?;

        let mut import_req = crate::email::import::EmailImportRequest::new();
        let import_create_id = {
            // Without a Sent copy it is held until the send resolves, as in
            // `send_message`.
            let hold = sent_mailbox
                .is_none()
                .then(|| super::held_send::imported_hold_keywords(&blob.blob_id, &draft_mailbox));
            let entry = import_req.email(blob.blob_id);
            entry.mailbox_ids([draft_mailbox.clone()]);
            match hold {
                Some(hold) => entry.keywords(hold),
                None => entry.keywords([crate::email::keyword::Keyword::parse(DRAFT_KEYWORD)
                    .expect("valid standard keyword")]),
            };
            entry.create_id()
        };

        let mut submission_set = EmailSubmissionSet::new();
        {
            let submit = submission_set.create_with_id(SUBMISSION_CREATE_ID);
            submit.identity_id(identity);
            if let Some(recipients) = receipt_recipients {
                submit.envelope(
                    SubmissionAddress::new(String::new()),
                    recipients
                        .into_iter()
                        .map(|recipient| SubmissionAddress::new(recipient.address)),
                );
            }
        }
        let on_success = if let Some(sent) = sent_mailbox.as_ref() {
            submission_set
                .on_success_update_email(SUBMISSION_CREATE_ID)
                .submitted_to_sent(sent, Some(&draft_mailbox));
            OnSuccess::File
        } else {
            OnSuccess::Hold
        };

        let mut batch = mail.build();
        // Asks for `createdIds`, as `send_message` does.
        batch.created_ids = Some(std::collections::HashMap::new());
        let import_handle = batch
            .call(import_req)
            .map_err(to_acct_err(AccountOperation::Send))?;
        submission_set
            .create_with_id(SUBMISSION_CREATE_ID)
            .email_id_creation_ref(import_create_id.clone());
        let submission_handle = batch
            .call_as(submission_set)
            .map_err(to_acct_err(AccountOperation::Send))?;

        let mut response = batch
            .send()
            .await
            .map_err(send_boundary_error(AccountOperation::Send, None))?;
        let listed_submission = response.created_id(SUBMISSION_CREATE_ID);
        let mut submission_state = None;
        let submission_result = response
            .get(&submission_handle)
            .and_then(|mut result| {
                submission_state = result.new_state().cloned();
                result.created(SUBMISSION_CREATE_ID)
            })
            .map_err(|error| {
                submission_create_error(error, &listed_submission, AccountOperation::Send)
            });
        let email_result = response.get(&import_handle).map(|result| {
            let imported_state =
                state_cache::set_transition(result.old_state(), Some(result.new_state()));
            (result, imported_state)
        });
        // The state right after this request's own import (see the
        // create path).
        let created_state = email_result
            .as_ref()
            .ok()
            .map(|(result, _)| result.new_state().clone());

        if let Ok((_, transition)) = email_result.as_ref() {
            email_states.observe_set(transition.clone()).await;
        }
        let submission = match submission_result {
            Ok(submission) => submission,
            Err((error, rejected)) => {
                let leg = email_leg(
                    email_result.and_then(|(mut result, _)| result.created(&import_create_id)),
                    response.created_id(&import_create_id),
                );
                // The Email is destroyed only on a proven refusal, and only
                // when this call created it.
                let cleanup = match (&leg, rejected) {
                    (EmailLeg::Created(email), true) => Some(
                        discard_created_send_email(
                            &mail,
                            &submission_account,
                            email,
                            created_state.as_ref(),
                        )
                        .await,
                    ),
                    _ => None,
                };
                return Err(failed_submission(
                    error,
                    rejected,
                    leg.public(|id| mail.public_id(id)),
                    cleanup,
                ));
            }
        };
        let created = CreateEvidence::read(
            email_result.map(|(mut result, _)| result.created(&import_create_id)),
            AccountOperation::Send,
        );
        let email_result = submitted_email_id(
            created,
            response.created_id(&import_create_id),
            &submission,
            AccountOperation::Send,
        );
        let handle = named_submission(&submission, listed_submission);
        // The implicit Email/set's state follows the import; its per-item
        // answer for the imported Email decides the Sent copy.
        let (implicit_email_state, implicit) = match &email_result {
            _ if on_success == OnSuccess::Hold => (None, ImplicitOutcome::Applied),
            SubmittedEmail::Identified(email_id) => {
                take_implicit_email_set(&mut response, &submission_handle, email_id, on_success)
            }
            _ => take_unattributed_implicit(&mut response, &submission_handle),
        };
        email_states.observe_set(implicit_email_state).await;
        let email_id = match email_result {
            SubmittedEmail::Identified(email_id) => email_id,
            SubmittedEmail::Unidentified => {
                let receipt =
                    unidentified_receipt(handle.as_deref(), implicit, on_success, false, |id| {
                        mail.public_id(id)
                    });
                return Ok(match on_success {
                    OnSuccess::Hold => receipt.with_staging(still_held(None)),
                    OnSuccess::File => receipt,
                });
            }
            SubmittedEmail::Contradicted { error, created } => {
                let public_submission = handle.as_deref().map(|id| mail.public_id(id));
                return Err(acknowledged_send_error(
                    error,
                    created,
                    public_submission.as_deref(),
                ));
            }
        };
        let email = ObjectId(mail.public_id(email_id.as_str()));
        if on_success == OnSuccess::Hold {
            let disposed = super::declined::Accepted {
                mail: &mail,
                owner: &submission_account,
                email: &email_id,
                drafts: &draft_mailbox,
                submission: handle
                    .map(crate::email_submission::EmailSubmissionId::new)
                    .as_ref(),
                own: true,
                status: submission.undo_status().copied(),
                created_at: submission_state.as_ref(),
                may_be_unheld: false,
                held_at: created_state.as_ref(),
            }
            .settle()
            .await;
            return Ok(declined_receipt(disposed, email));
        }
        let id = submitted_email_ref(&implicit, &email);
        let (sent_copy, staging) = implicit_sent_copy(implicit, on_success, Some(email), false);
        // deliveryStatus is asynchronous delivery evidence, not the SMTP
        // acceptance transcript for this submission. Even delivered=no can
        // describe a later bounce after acceptance. An Outlook user must not
        // be invited to resend an accepted message from that evidence; leave
        // recipients_not_accepted empty rather than reinterpret delivery as
        // submission refusal. This applies to scheduled submissions too.
        Ok(receipt(id, sent_copy, staging))
    })
}

/// How a refused send's cleanup of its own Email ended.
#[derive(Debug)]
pub(super) enum SendCleanup {
    /// The guarded destroy was sent; this is its compensation outcome.
    Ran(CompensationOutcome),
    /// The working copy was left where it is, for `reason` (support-only
    /// text). `submitted_elsewhere`: an EmailSubmission names the Email, so
    /// another client may already be sending this message.
    Kept {
        reason: &'static str,
        submitted_elsewhere: bool,
    },
}

/// Guarded destroys a refused send's cleanup tries before keeping the copy.
const CLEANUP_ATTEMPTS: usize = 3;
/// `Email/changes` pages one cleanup recheck reads before giving up.
const CLEANUP_CHANGE_PAGES: usize = 8;

/// Remove the Email a refused send created, unless anyone else has acted on
/// it since. Once the refusal is answered the Email is a visible draft, and
/// an Outlook user expects a refused send to leave no stray copy but never
/// to lose what another device or a delegate did with it in between: an
/// edit, a move to another folder, a flag, a submission of their own.
///
/// So the destroy is guarded by `ifInState` set to the Email state the
/// send's own create (or import) answered with, the state that proves the
/// Email untouched since it was made. A `stateMismatch` is provably not
/// applied, and is rechecked with `Email/changes` from the guard: the Email
/// named in `updated` or `destroyed` (or, contradicting its creation, in
/// `created`) is kept; untouched, the destroy is retried guarded by the
/// walk's `newState`. Before every attempt an `EmailSubmission/query` asks
/// whether a submission names the Email (`ifInState` covers Email state
/// only, and a submission need not move it); one that does keeps the copy
/// and blocks replay. Any read that cannot establish safety (no usable
/// state, a failed or inconsistent changes walk, a failed query, attempts
/// exhausted) keeps the copy, because the destroy provably did not apply.
/// A submission created between the query and the destroy without moving
/// Email state is not seen, the limit `draft_discard` documents too.
///
/// A destroy that ran keeps its mapping: `CompensationOutcome::from_error`,
/// with a decoded response missing the `destroyed(id)` result (mapped to
/// `Protocol(PartialResponse)`) `Unconfirmed`, as the destroy may have
/// applied. A destroy answered `notFound` keeps nothing: the Email is
/// already gone, but this call did not remove it.
pub(super) async fn discard_created_send_email(
    mail: &MailAccount,
    submission: &SubmissionAccount,
    email_id: &EmailId,
    created_state: Option<&crate::core::id::ObjectState<Email>>,
) -> SendCleanup {
    const OP: AccountOperation = AccountOperation::Send;
    let kept = |reason| SendCleanup::Kept {
        reason,
        submitted_elsewhere: false,
    };
    let Some(mut guard) = created_state
        .filter(|state| !state.as_str().is_empty())
        .cloned()
    else {
        return kept(
            "the send's Email answer carried no state to guard the cleanup, so the message's working copy was kept",
        );
    };
    for _ in 0..CLEANUP_ATTEMPTS {
        match super::draft_update::email_submitted(submission, email_id).await {
            Ok(false) => {}
            Ok(true) => {
                return SendCleanup::Kept {
                    reason: "an EmailSubmission names the message's Email, so it was kept and may be sending",
                    submitted_elsewhere: true,
                };
            }
            Err(_) => {
                return kept(
                    "the submission check before the cleanup failed, so the message's working copy was kept",
                );
            }
        }
        let target = email_id.clone();
        let destroyed = crate::sync::mail_set::execute(
            mail,
            crate::sync::mail_set::Guard::Exact(&guard),
            || Ok(EmailSet::new().destroy([target.clone()])),
        )
        .await;
        let mut response = match destroyed {
            Ok(response) => response,
            Err(error) if crate::sync::error::is_state_mismatch(&error) => {
                match changed_since(mail, guard, email_id).await {
                    Recheck::Untouched(next) => {
                        guard = next;
                        continue;
                    }
                    Recheck::Touched => {
                        // The change may be a rival send filing or removing
                        // this Email: ask again, so a rival submission still
                        // blocks replay.
                        let submitted_elsewhere = matches!(
                            super::draft_update::email_submitted(submission, email_id).await,
                            Ok(true)
                        );
                        return SendCleanup::Kept {
                            reason: if submitted_elsewhere {
                                "another client submitted the message's Email after the refusal, so it was kept and may be sending"
                            } else {
                                "another client changed the message's Email after the refusal, so it was kept"
                            },
                            submitted_elsewhere,
                        };
                    }
                    Recheck::Unknown => {
                        return kept(
                            "the Email changed and the cleanup could not read what changed, so the message's working copy was kept",
                        );
                    }
                }
            }
            Err(error) => return SendCleanup::Ran(destroy_outcome(to_acct_err(OP)(error))),
        };
        let answer = response.destroyed(email_id);
        if let Err(crate::Error::Set(set_error)) = &answer
            && matches!(
                set_error.error_type(),
                crate::core::set::SetErrorType::NotFound
            )
        {
            return kept("the message's Email was already gone when the cleanup ran");
        }
        return match crate::sync::mail_set::classify_set_response(
            answer,
            bifrost_types::ObjectId(mail.public_id(email_id.as_str())),
            OP,
        ) {
            bifrost_types::ItemOutcome::Succeeded(_) => {
                SendCleanup::Ran(CompensationOutcome::Succeeded)
            }
            bifrost_types::ItemOutcome::Failed(failure) => {
                SendCleanup::Ran(destroy_outcome(failure.error))
            }
            bifrost_types::ItemOutcome::Uncertain(uncertain) => {
                SendCleanup::Ran(CompensationOutcome::Unconfirmed(uncertain.error))
            }
        };
    }
    kept("the Email kept changing under the cleanup, so the message's working copy was kept")
}

fn destroy_outcome(error: AccountError) -> CompensationOutcome {
    if matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Protocol(
            bifrost_types::ProtocolErrorKind::PartialResponse
        )
    ) {
        CompensationOutcome::Unconfirmed(error)
    } else {
        CompensationOutcome::from_error(error)
    }
}

/// What `Email/changes` from a refused cleanup guard says about the Email.
enum Recheck {
    /// Not named by any change; the destroy may be retried under this state.
    Untouched(crate::core::id::ObjectState<Email>),
    /// Named as updated, destroyed or created since the guard.
    Touched,
    /// The walk failed, did not correlate with its `sinceState`, gave no
    /// usable `newState`, or did not finish within its page bound.
    Unknown,
}

async fn changed_since(
    mail: &MailAccount,
    mut since: crate::core::id::ObjectState<Email>,
    email_id: &EmailId,
) -> Recheck {
    for _ in 0..CLEANUP_CHANGE_PAGES {
        let Ok(changes) = mail
            .call(crate::email::EmailChanges::new(since.clone()))
            .await
        else {
            return Recheck::Unknown;
        };
        if changes.old_state() != &since || changes.new_state().as_str().is_empty() {
            return Recheck::Unknown;
        }
        if [changes.created(), changes.updated(), changes.destroyed()]
            .iter()
            .any(|ids| ids.contains(email_id))
        {
            return Recheck::Touched;
        }
        let more = changes.has_more_changes();
        since = changes.into_new_state();
        if !more {
            return Recheck::Untouched(since);
        }
    }
    Recheck::Unknown
}

/// [`draft_send_at`] with no origination instant: the stored draft goes out
/// as it stands.
#[cfg(test)]
pub(crate) fn draft_send(
    submission: SubmissionAccount,
    draft: bifrost_types::DraftHandle,
    save_to_sent: Option<bool>,
    scheduled: Option<SystemTime>,
    max_delayed_send: usize,
) -> AccountFuture<Result<bifrost_types::SendReceipt, AccountError>> {
    draft_send_at(
        submission,
        draft,
        save_to_sent,
        scheduled,
        None,
        max_delayed_send,
    )
}

/// Submit a stored draft. With an `origination` instant (the moment the user
/// pressed Send, replayed by an outbox), an unsigned draft goes out as a
/// staging Email whose `Date` is that instant, and the draft is retired once
/// the send is accepted: RFC 8621 makes a stored Email's Date immutable, and
/// an Outlook user expects a queued message to carry the time they sent it,
/// as IMAP and Gmail do. `staged_send` documents the protocol and its
/// concurrency rules. Without an instant, or for a DKIM-signed draft, the
/// stored Email is submitted as it stands.
///
/// `save_to_sent = Some(false)` files nothing. An Outlook user who declines
/// the copy expects the message gone from Drafts, and never a message they
/// filed in another folder to disappear. They also expect to stop, or move,
/// a send that has not gone out. So the submission holds the Email
/// (`held_send`), and it is removed by a guarded write of its own once the
/// send is final (`declined`): destroyed when Drafts is its only mailbox,
/// else taken out of Drafts. The decline needs a Drafts mailbox to tell a
/// working copy from a filing, so without one the send is refused before
/// anything is submitted; it needs no Sent mailbox.
pub(crate) fn draft_send_at(
    submission: SubmissionAccount,
    draft: bifrost_types::DraftHandle,
    save_to_sent: Option<bool>,
    scheduled: Option<SystemTime>,
    origination: Option<SystemTime>,
    max_delayed_send: usize,
) -> AccountFuture<Result<bifrost_types::SendReceipt, AccountError>> {
    let email_states = submission.email_states.clone();

    Box::pin(async move {
        let submission_account = submission.clone();
        let mail = submission
            .view::<crate::core::capability::Mail>()
            .map_err(to_acct_err(AccountOperation::DraftSend))?;

        let op = AccountOperation::DraftSend;
        let window = std::time::Duration::from_secs(max_delayed_send as u64);
        // The requested instant is serialized at full precision, so checking
        // it is checking the wire `holduntil`.
        let validate = |at: SystemTime| {
            bifrost_types::validate_scheduled(at, Some(window)).map_err(|error| {
                error
                    .into_builder()
                    .operation(op)
                    .protocol(bifrost_types::Protocol::Jmap)
                    .try_build()
                    .expect("valid scheduled draft refusal")
            })
        };
        let hold_until = if let Some(at) = scheduled {
            if max_delayed_send == 0 {
                return Err(crate::sync::error::unsupported_error(
                    op,
                    None,
                    bifrost_types::UnsupportedReason::ScheduledSendUnavailable,
                    "JMAP relay advertises no scheduled-send window",
                ));
            }
            validate(at)?;
            Some(checked_timestamp(at, op)?.to_string())
        } else {
            None
        };
        // Refused before any wire contact, as every provider refuses an
        // instant RFC 5322 cannot write.
        let origination = origination
            .map(|at| {
                bifrost_types::compose::validate_origination_date(
                    at,
                    bifrost_types::Protocol::Jmap,
                    op,
                )
            })
            .transpose()?;

        let draft_id = EmailId::new(mail.family_wire(&draft.0, op)?);
        let public_email = mail.public_id(draft_id.as_str());
        let scope = ErrorScope::Message {
            id: ObjectId(public_email.clone()),
        };
        // These reads cannot have submitted anything, so a transient
        // failure is safe to retry even though DraftSend itself is not.
        let read_error = |error: AccountError| {
            error
                .into_builder()
                .scope(scope.clone())
                .idempotency_override(true)
                .try_build()
                .expect("valid draft preflight error")
        };
        // Two sends of one draft must not both submit it, or the message
        // goes out twice. Each attempt first reads the EmailSubmission state
        // (before the draft and the eligibility query, so a send another
        // caller completes after any of these reads still moves it), then
        // submits under `ifInState` with that state: of two concurrent
        // `draft_send` calls only the first create lands, and the other's
        // `stateMismatch` (a method-level refusal, provably not applied)
        // re-runs the whole preflight, which then finds the winner's pending
        // or final submission and refuses. Unrelated submission traffic also
        // moves the state; a bounded number of attempts absorbs it, then the
        // mismatch surfaces as the refusal it is. Limits: a server that
        // discards a submission once accepted (RFC 8621 lets a plain relay
        // do so) leaves nothing for a later read to find. A reschedule of
        // the same Email, between its cancel and its replacement, is seen by
        // either side: the replacement is guarded the same way and queries
        // for this send first (`reschedule_send`).
        //
        // A restamped send submits a staging Email rather than the draft, so
        // the preflight also reads the staging Emails linked to the draft,
        // after the submission state and before the draft itself: a pending
        // or final submission naming one is this draft's send, already
        // accepted, and the call completes it instead of sending again,
        // whatever state the draft is in (see `staged_send`). So does one that
        // records its acceptance itself, once the server no longer lists the
        // submission. One no
        // submission names but a reschedule or cancel has claimed is a
        // schedule between its withdrawal and its replacement: sending the
        // draft now would send the message twice, so the call refuses and
        // may be retried. The claim is read after the submission state, so
        // a replacement or cancel landing later fails the guarded create.
        // One whose send was cancelled is removed before the draft goes out
        // in its place.
        let mut attempts_left = DRAFT_SEND_ATTEMPTS;
        // The restamped bytes' blob, uploaded once: `Some(None)` is a draft
        // that goes out as stored (DKIM-signed).
        let mut staged = None;
        // An Outlook user's message goes out even when the server will not
        // take its flags: an import refused for its keywords is tried once
        // more without the draft's own, and if that is still too many without
        // `$seen`.
        let mut inherit = true;
        let mut mark_seen = true;
        let declined = save_to_sent == Some(false);
        let (
            submission,
            listed_submission,
            mut response,
            submission_handle,
            prior_state,
            import,
            drafts,
            submission_created_at,
            draft_state,
        ) = loop {
            attempts_left -= 1;
            let submission_state = submission
                .call(
                    crate::email_submission::EmailSubmissionGet::new()
                        .ids(Vec::<crate::email_submission::EmailSubmissionId>::new()),
                )
                .await
                .map_err(to_acct_err(op))
                .map_err(read_error)?
                .state()
                .clone();
            let stagings = super::staged_send::judge_all(&mail, &submission, &draft_id)
                .await
                .map_err(to_acct_err(op))
                .map_err(read_error)?;
            // One the server still lists says the most about the send.
            let live = |staged: &super::staged_send::Judged| match &staged.fate {
                super::staged_send::Fate::Live(found) => Some(found.clone()),
                _ => None,
            };
            let accepted = stagings
                .iter()
                .find(|staged| live(staged).is_some())
                .or_else(|| {
                    stagings
                        .iter()
                        .find(|staged| staged.fate == super::staged_send::Fate::Accepted)
                });
            if let Some(staged) = accepted {
                return Ok(complete_staged_send(
                    &mail,
                    &submission,
                    &draft_id,
                    staged.id(),
                    staged.check.as_ref(),
                    live(staged).as_ref(),
                )
                .await);
            }
            super::staged_send::settle_all(&mail, &submission, stagings, &draft_id, op)
                .await
                .map_err(read_error)?;
            let from_fields = Header::as_raw("From", true);
            let mut properties = vec![
                EmailProperty::Id,
                EmailProperty::Keywords,
                EmailProperty::From,
                EmailProperty::Header(from_fields.clone()),
            ];
            if hold_until.is_some() {
                properties.extend([EmailProperty::To, EmailProperty::Cc, EmailProperty::Bcc]);
            }
            if origination.is_some() {
                properties.extend([EmailProperty::BlobId, EmailProperty::MailboxIds]);
            }
            let response = mail
                .call(
                    EmailGet::new()
                        .ids([draft_id.clone()])
                        .properties(properties),
                )
                .await
                .map_err(to_acct_err(op))
                .map_err(read_error)?;
            let not_found = response.not_found().contains(&draft_id);
            let answer_context = response.answer_context;
            // The import of a staging Email is guarded by the state this read
            // proved the draft live and unsubmitted at.
            let draft_state = response.state().clone();
            let draft = crate::sync::single_get::require_one(
                response.into_list(),
                |email| email.id() == Some(&draft_id),
                not_found,
                answer_context,
                draft_id.as_str(),
                op,
                scope.clone(),
            )
            .map_err(read_error)?;
            // Sending preserves the Email id. An Outlook user expects a stale
            // draft handle to refuse after filing clears $draft, and a handle to
            // a message already scheduled or sent never to send it again: a
            // failed Sent move leaves $draft set on a submitted Email, so the
            // same eligibility check `draft_update` and `draft_discard` run also
            // looks for a pending or final submission naming it. A send racing
            // this one is caught by the guarded submission below; a server that
            // purged a `final` submission hides the earlier send.
            super::draft_update::check_editable(&mail, &draft, &draft_id, Some(&submission), op)
                .await?;
            // Email.from projects the last From field. Check the raw field
            // count before using that projection: a user expects an ambiguous
            // saved author to be flagged before the message leaves Drafts.
            let from = match (draft.header(&from_fields), draft.from()) {
                (Some(HeaderValue::AsTextAll(fields)), Some([address])) if fields.len() == 1 => {
                    Some(address_from_jmap(address))
                }
                _ => None,
            }
            .filter(|address| !address.address.trim().is_empty())
            .ok_or_else(|| {
                invalid_draft_send_input(
                    scope.clone(),
                    "The draft requires one From field with a single address.",
                )
            })?;
            // A payload that a cancel may return to Drafts must be able to
            // name the draft it replaces; a draft whose id does not fit in a
            // keyword goes out as stored.
            // Even an immediate send can still be pending. An Outlook
            // user cancelling it expects one editable draft back even
            // when the move to Sent failed.
            let inherits = inherit
                && crate::sync::mail_set::inherited_keywords(&draft)
                    .any(|keyword| !matches!(keyword.as_str(), DRAFT_KEYWORD | "$seen"));
            if !super::staged_send::can_name(&draft_id) {
                staged = Some(None);
            }
            if let (Some(at), None) = (origination, &staged) {
                staged = Some(
                    restamp_draft(&mail, &draft, at, &from, scope.clone())
                        .await
                        .map_err(read_error)?,
                );
            }
            let restamped = staged.clone().flatten();
            let mut submission_set = EmailSubmissionSet::new().if_in_state(submission_state);
            let submit = submission_set.create_with_id(SUBMISSION_CREATE_ID);
            if restamped.is_none() {
                submit.email_id(draft_id.clone());
            }
            if let Some(hold_until) = hold_until.clone() {
                let recipients = [draft.to(), draft.cc(), draft.bcc()]
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(address_from_jmap)
                    .collect::<Vec<_>>();
                if recipients.is_empty()
                    || recipients
                        .iter()
                        .any(|address| address.address.trim().is_empty())
                {
                    return Err(scheduled_requires_envelope(op));
                }
                let mut seen = std::collections::HashSet::new();
                submit.envelope(
                    SubmissionAddress::new(from.address.clone())
                        .with_parameter("holduntil", Some(hold_until)),
                    recipients
                        .iter()
                        .filter(|&address| seen.insert(address.address.as_str()))
                        .map(submission_address_from_compose),
                );
            }
            // The same reconciled read a send makes: a repeated or contradicted
            // id fails it rather than letting row order choose.
            let identities = sending_identities(&mail, op, None)
                .await
                .map_err(read_error)?;
            // RFC 8621 requires identityId for both immediate and delayed sends.
            submit.identity_id(draft_sending_identity(&identities, &from.address)?);
            // Sent and Drafts in one `Mailbox/get`: the submission patch
            // needs the Drafts id to un-file the draft by path rather than
            // by replacing `mailboxIds` wholesale.
            let mut roles = role_mailboxes(
                &mail,
                &[FolderRole::Sent, FolderRole::Drafts],
                AccountOperation::DraftSend,
            )
            .await?;
            let draft_mailbox = roles.remove(&FolderRole::Drafts);
            let on_success = submission_set.on_success_update_email(SUBMISSION_CREATE_ID);
            if !declined {
                let sent_mailbox = roles
                    .remove(&FolderRole::Sent)
                    .ok_or_else(|| missing_role_mailbox(AccountOperation::DraftSend))?;
                if restamped.is_some() {
                    // Imported without $draft. A late implicit patch can
                    // race a cancel and move the copy, but must never clear
                    // the $draft the cancel put back on the only copy.
                    if let Some(drafts) = &draft_mailbox
                        && drafts != &sent_mailbox
                    {
                        on_success.mailbox_id(drafts, false);
                    }
                    on_success.mailbox_id(&sent_mailbox, true);
                } else {
                    on_success.submitted_to_sent(&sent_mailbox, draft_mailbox.as_ref());
                }
            } else {
                let drafts = draft_mailbox
                    .as_ref()
                    .ok_or_else(|| missing_role_mailbox(AccountOperation::DraftSend))?;
                if restamped.is_none() {
                    super::held_send::hold_stored(
                        on_success,
                        &draft_id,
                        drafts,
                        &super::held_send::Carrier::Unknown,
                    );
                }
            }
            if let Some(restamped) = &restamped {
                super::staged_send::accept(on_success, &restamped.check);
            }
            // The staging Email: outside the draft lifecycle (no `$draft`, so
            // no door offers it for editing or sending), in Drafts (or where
            // the draft is, on an account with no Drafts role), linked to
            // the draft by keyword. Imported in the same request as its
            // submission, guarded by the state the draft was proved live at:
            // a draft edited or discarded since fails the import, and the
            // submission's creation reference then sends nothing.
            let import = restamped.map(|restamped| {
                let Restamped {
                    blob,
                    message_id,
                    check,
                } = restamped;
                let mut import = crate::email::import::EmailImportRequest::new()
                    .if_in_state(draft_state.clone());
                let create_id = {
                    let entry = import.email(blob);
                    match draft_mailbox.as_ref() {
                        Some(drafts) => entry.mailbox_ids([drafts.clone()]),
                        None => entry.mailbox_ids(draft.mailbox_ids().into_iter().cloned()),
                    };
                    let hold = draft_mailbox.as_ref().filter(|_| declined).map(|drafts| {
                        super::staged_send::HeldImport {
                            message_id: &message_id,
                            drafts,
                        }
                    });
                    entry.keywords(super::staged_send::import_keywords(
                        &draft,
                        super::staged_send::staging_keyword(&mail, &draft_id),
                        &check,
                        inherits,
                        mark_seen,
                        super::staged_send::source_keyword(&check, &draft_id)
                            .expect("restamping requires a representable draft id"),
                        hold,
                    ));
                    entry.received_at(jiff::Timestamp::now());
                    entry.create_id()
                };
                submission_set
                    .create_with_id(SUBMISSION_CREATE_ID)
                    .email_id_creation_ref(create_id.clone());
                (import, create_id)
            });
            // A slow preflight must not submit for a release time that has
            // already passed: the check runs again just before each dispatch.
            if let Some(at) = scheduled {
                validate(at)?;
            }
            let prior_state = email_states.guard().await;
            let mut request = mail.build();
            // Asks for `createdIds`, as the other send doors do: its
            // `submit0` entry can name a handle the create answer left out.
            request.created_ids = Some(std::collections::HashMap::new());
            let import = match import {
                Some((import, create_id)) => Some((
                    request
                        .call(import)
                        .map_err(to_acct_err(AccountOperation::DraftSend))?,
                    create_id,
                )),
                None => None,
            };
            let submission_handle = request
                .call_as(submission_set)
                .map_err(to_acct_err(AccountOperation::DraftSend))?;
            let mut response = request.send().await.map_err(send_boundary_error(
                AccountOperation::DraftSend,
                Some(EmailId::new(public_email.clone())),
            ))?;
            // The staging Email this request imported, and the state its
            // import produced (the guard of a refused send's cleanup). An
            // import refused for a moved Email state sent nothing: the
            // draft changed, so the whole preflight runs again.
            let mut imported = None;
            let mut import_failure = None;
            if let Some((handle, create_id)) = &import {
                match response.get(handle) {
                    Ok(mut result) => {
                        let state = result.new_state().clone();
                        email_states
                            .observe_set(state_cache::set_transition(
                                result.old_state(),
                                Some(result.new_state()),
                            ))
                            .await;
                        let id = match result.created(create_id) {
                            Ok(email) => email.id().cloned(),
                            Err(error) => {
                                if matches!(error, crate::Error::Set(_)) {
                                    import_failure = Some(error);
                                }
                                None
                            }
                        };
                        imported = Some((id, state));
                    }
                    Err(error)
                        if attempts_left > 0 && crate::sync::error::is_state_mismatch(&error) =>
                    {
                        continue;
                    }
                    Err(error) => import_failure = Some(error),
                }
            }
            // A proven refusal is the plain leaf (a lone `NotApplied` primary);
            // anything else is an uncertain submission of the caller's draft,
            // which `draft_send` never compensates.
            let listed = response.created_id(SUBMISSION_CREATE_ID);
            let mut submission_created_at = None;
            let created = response.get(&submission_handle).and_then(|mut result| {
                submission_created_at = result.new_state().cloned();
                result.created(SUBMISSION_CREATE_ID)
            });
            // A staging Email this request imported whose submission was
            // provably refused is removed: only this request could have
            // submitted it (no call reuses another's staging Email), so
            // nothing hides behind it. The cleanup's own guard and
            // submission check still apply.
            let discard_staging = |imported: Option<(Option<EmailId>, _)>| async {
                if let Some((Some(staging), state)) = imported {
                    discard_created_send_email(&mail, &submission, &staging, Some(&state)).await;
                }
            };
            match created {
                Ok(created) => {
                    let import = import.map(|(_, create_id)| (create_id, imported));
                    break (
                        created,
                        listed,
                        response,
                        submission_handle,
                        prior_state,
                        import,
                        draft_mailbox,
                        submission_created_at,
                        draft_state,
                    );
                }
                // A mismatch the map contradicts may have queued this
                // attempt: it is never retried into a second submission.
                Err(error)
                    if attempts_left > 0
                        && crate::sync::error::is_state_mismatch(&error)
                        && !refusal_contradicted(&error, &listed) =>
                {
                    discard_staging(imported).await;
                }
                Err(error) => {
                    let (error, rejected) =
                        submission_create_error(error, &listed, AccountOperation::DraftSend);
                    if rejected
                        && (inherits || mark_seen)
                        && import_failure
                            .as_ref()
                            .is_some_and(super::staged_send::refused_for_keywords)
                    {
                        // Provably nothing was submitted. Not one of the
                        // attempts that absorb moved states, so it is given
                        // back; each of the two happens once.
                        if inherits {
                            inherit = false;
                        } else {
                            mark_seen = false;
                        }
                        attempts_left += 1;
                        continue;
                    }
                    return Err(if rejected {
                        discard_staging(imported).await;
                        // A refused submission behind a failed import was
                        // refused for want of the Email: the import's own
                        // failure is the cause worth reporting.
                        match import_failure {
                            Some(import_error) => to_acct_err(op)(import_error),
                            None => error,
                        }
                    } else {
                        uncertain_submission(error, Some(&EmailId::new(&public_email)))
                    });
                }
            }
        };
        // The submission is already committed. A failed cache refresh must
        // not turn that success into an error that invites a duplicate send;
        // the stale state will be reconciled by the next conditional mutation.
        // The Email that went out: the draft itself, or the staging Email,
        // named by the same three sources a raw send reads.
        let submitted = match &import {
            None => SubmittedEmail::Identified(draft_id.clone()),
            Some((create_id, imported)) => submitted_email_id(
                match imported {
                    Some((Some(id), _)) => CreateEvidence::Named(id.clone()),
                    _ => CreateEvidence::Unknown,
                },
                response.created_id(create_id),
                &submission,
                op,
            ),
        };
        let handle = named_submission(&submission, listed_submission);
        let (implicit_state, implicit) = match &submitted {
            SubmittedEmail::Identified(email_id) => take_implicit_email_set(
                &mut response,
                &submission_handle,
                email_id,
                OnSuccess::File,
            ),
            _ => take_unattributed_implicit(&mut response, &submission_handle),
        };
        // The state the submission's patch left, when nothing moved it since
        // the import of the staging Email, or since the read of a stored draft.
        let unmoved = match &import {
            Some((_, imported)) => imported.as_ref().map(|(_, state)| state.clone()),
            None => Some(draft_state),
        };
        let held_at = implicit_state
            .as_ref()
            .filter(|(before, _)| Some(before) == unmoved.as_ref())
            .map(|(_, after)| after.clone());
        if implicit_state.is_some() {
            email_states.observe_set(implicit_state).await;
        } else if let Ok(fresh) = crate::sync::mail_set::probe_email_state(&mail).await {
            email_states
                .observe_probe(prior_state.as_ref(), fresh)
                .await;
        }
        // The send was accepted: a staged one retires the draft it replaced.
        // A failed retirement rides the receipt.
        let check = staged.flatten().map(|restamped| restamped.check);
        let source_draft = if import.is_some() {
            let payload = match &submitted {
                SubmittedEmail::Identified(email_id) => Some(email_id),
                _ => None,
            };
            retire_source(&mail, &draft_id, payload, check.as_ref(), drafts.as_ref()).await
        } else {
            None
        };
        let source_retired = source_draft.is_none();
        let with_retirement = |receipt: bifrost_types::SendReceipt| match source_draft {
            Some(leftover) => receipt.with_source_draft(leftover),
            None => receipt,
        };
        let email_id = match submitted {
            SubmittedEmail::Identified(email_id) => email_id,
            SubmittedEmail::Unidentified => {
                // Declined, the payload is a working copy nothing can
                // address: held, it waits for its send. Its draft was not
                // retired, for want of the payload to check.
                let on_success = if declined {
                    OnSuccess::Hold
                } else {
                    OnSuccess::File
                };
                let stays = (declined && scheduled.is_none()).then(|| kept_as_evidence(None));
                let with_retirement = |receipt: bifrost_types::SendReceipt| {
                    with_retirement(match stays {
                        Some(stays) => receipt.with_staging(stays),
                        None => receipt,
                    })
                };
                return Ok(with_retirement(unidentified_receipt(
                    handle.as_deref(),
                    implicit,
                    on_success,
                    scheduled.is_some(),
                    |id| mail.public_id(id),
                )));
            }
            SubmittedEmail::Contradicted { error, created } => {
                let public_submission = handle.as_deref().map(|id| mail.public_id(id));
                return Err(acknowledged_send_error(
                    error,
                    created,
                    public_submission.as_deref(),
                ));
            }
        };
        let email = ObjectId(mail.public_id(email_id.as_str()));
        let scheduled_id = scheduled.is_some().then(|| {
            scheduled_ref(handle.as_deref(), Some(&email), |native| {
                mail.public_id(native)
            })
        });
        let handle = handle.map(crate::email_submission::EmailSubmissionId::new);
        let accepted = drafts.as_ref().map(|drafts| super::declined::Accepted {
            mail: &mail,
            owner: &submission_account,
            email: &email_id,
            drafts,
            submission: handle.as_ref(),
            own: true,
            status: submission.undo_status().copied(),
            created_at: submission_created_at.as_ref(),
            may_be_unheld: import.is_none() && !matches!(implicit, ImplicitOutcome::Applied),
            held_at: held_at.as_ref(),
        });
        // While the draft may still be sendable, the staging Email is what a
        // repeated send recognizes the message by.
        if !source_retired && let (Some(accepted), Some(check)) = (&accepted, &check) {
            accepted.record(&draft_id, check).await;
        }
        if declined {
            use bifrost_types::{SentCopy, SubmissionRef};
            if !source_retired {
                return Ok(with_retirement(match scheduled_id {
                    Some(id) => receipt(id, SentCopy::NotRequested, None),
                    None => receipt(
                        SubmissionRef::Message(email.clone()),
                        SentCopy::NotRequested,
                        Some(kept_as_evidence(Some(email))),
                    ),
                }));
            }
            let disposed = accepted
                .expect("a decline requires a Drafts role")
                .settle()
                .await;
            return Ok(match scheduled_id {
                None => declined_receipt(disposed, email),
                Some(id) => declined_schedule_receipt(id, disposed, email),
            });
        }
        let id = scheduled_id.unwrap_or_else(|| submitted_email_ref(&implicit, &email));
        let (sent_copy, staging) =
            implicit_sent_copy(implicit, OnSuccess::File, Some(email), scheduled.is_some());
        // deliveryStatus is asynchronous delivery evidence, not the SMTP
        // acceptance transcript for this submission. Even delivered=no can
        // describe a later bounce after acceptance. An Outlook user must not
        // be invited to resend an accepted message from that evidence; leave
        // recipients_not_accepted empty rather than reinterpret delivery as
        // submission refusal. This applies to scheduled submissions too.
        Ok(with_retirement(receipt(id, sent_copy, staging)))
    })
}

/// The receipt record of an Email that should have left Drafts after a send.
/// The user needs to know it may still be there, because a sent message in
/// Drafts invites sending it again.
fn leftover_in_drafts(
    email: Option<ObjectId>,
    outcome: bifrost_types::StagingOutcome,
    message: &str,
    detail: &str,
) -> bifrost_types::StagingEmail {
    bifrost_types::StagingEmail::new(
        email,
        bifrost_types::StagingAction::RemoveFromDrafts,
        outcome,
        bifrost_types::Warning::user_safe(
            bifrost_types::WarningKind::OperatorAttentionNeeded,
            message,
        )
        .with_protocol_detail(bifrost_types::DiagnosticText::support_only(detail)),
    )
}

/// Retire the draft an accepted staged send replaced by `payload`. `Some` is
/// the draft left over. An unnamed payload cannot be checked to stand for it
/// still, so the draft stays: a repeated send, or a discard, finds the
/// payload by its linkage keyword.
async fn retire_source(
    mail: &MailAccount,
    draft: &EmailId,
    payload: Option<&EmailId>,
    check: Option<&super::staged_send::DraftCheck>,
    drafts: Option<&crate::mailbox::MailboxId>,
) -> Option<bifrost_types::StagingEmail> {
    let Some(payload) = payload else {
        return Some(source_left(
            mail,
            draft,
            bifrost_types::StagingOutcome::NotAttempted,
            "the server did not name the submitted Email",
        ));
    };
    let failure = super::retire::retire(mail, draft, payload, check, drafts)
        .await
        .err()?;
    Some(source_left(mail, draft, failure.outcome, &failure.detail))
}

fn source_left(
    mail: &MailAccount,
    draft: &EmailId,
    outcome: bifrost_types::StagingOutcome,
    detail: &str,
) -> bifrost_types::StagingEmail {
    leftover_in_drafts(
        Some(ObjectId(mail.public_id(draft.as_str()))),
        outcome,
        "The message was accepted for sending, but its draft may remain in Drafts.",
        detail,
    )
}

/// The record of a staging Email kept because its source draft was not
/// retired: it is what a repeated send recognizes the message by.
fn kept_as_evidence(email: Option<ObjectId>) -> bifrost_types::StagingEmail {
    leftover_in_drafts(
        email,
        bifrost_types::StagingOutcome::Deferred,
        "Message sent. Its working copy stays in Drafts until the original draft is removed.",
        "the staging Email is kept as evidence of the send while its source draft remains",
    )
}

/// The record of the Email of an accepted send that may still be stopped.
fn still_held(email: Option<ObjectId>) -> bifrost_types::StagingEmail {
    leftover_in_drafts(
        email,
        bifrost_types::StagingOutcome::Held,
        "Message accepted. Its working copy stays in Drafts until the server reports it as sent.",
        "the submission is not known to be final",
    )
}

/// The record of the Email of a send that was cancelled right after it was
/// accepted. Only this says so: the receipt is that of an accepted send.
fn cancelled_already(email: ObjectId) -> bifrost_types::StagingEmail {
    leftover_in_drafts(
        Some(email),
        bifrost_types::StagingOutcome::Held,
        "The send was cancelled before the message went out. The message returns to Drafts.",
        "the submission reads canceled",
    )
}

/// The receipt of an accepted immediate send that declined its Sent copy.
fn declined_receipt(
    disposed: super::declined::Disposed,
    email: ObjectId,
) -> bifrost_types::SendReceipt {
    use super::declined::Disposed;
    use super::retire::Retired;
    use bifrost_types::{CorrelationToken, SentCopy, SubmissionRef};
    let message = SubmissionRef::Message(email.clone());
    let (id, leftover) = match disposed {
        Disposed::Removed(Retired::Gone) => {
            (SubmissionRef::Correlation(CorrelationToken(email.0)), None)
        }
        Disposed::Removed(Retired::Kept) => (message, None),
        Disposed::Held => (message, Some(still_held(Some(email)))),
        Disposed::Cancelled => (message, Some(cancelled_already(email))),
        Disposed::Left(failure) => (
            message,
            Some(leftover_in_drafts(
                Some(email),
                failure.outcome,
                "Message accepted for sending, but it may remain in Drafts.",
                &failure.detail,
            )),
        ),
    };
    receipt(id, SentCopy::NotRequested, leftover)
}

/// The receipt of an accepted schedule that declined its Sent copy.
fn declined_schedule_receipt(
    id: bifrost_types::SubmissionRef,
    disposed: super::declined::Disposed,
    email: ObjectId,
) -> bifrost_types::SendReceipt {
    use super::declined::Disposed;
    let leftover = match disposed {
        Disposed::Left(failure) => Some(leftover_in_drafts(
            Some(email),
            failure.outcome,
            "Message scheduled, but its draft may remain in Drafts after it is sent.",
            &failure.detail,
        )),
        Disposed::Cancelled => Some(cancelled_already(email)),
        Disposed::Removed(_) | Disposed::Held => None,
    };
    receipt(id, bifrost_types::SentCopy::NotRequested, leftover)
}

/// The record of the Email of a declined send the server accepted earlier and
/// cannot confirm now. Nothing says whether it went out, so the Email
/// stays, for the user to take back or remove.
fn unconfirmed_since(email: ObjectId) -> bifrost_types::StagingEmail {
    leftover_in_drafts(
        Some(email),
        bifrost_types::StagingOutcome::NotAttempted,
        "Message accepted for sending earlier. Its current status is unknown, so its working copy stays in Drafts.",
        "no readable submission of the staging Email",
    )
}

/// A restamped draft's uploaded message, the Message-ID minted for it and the
/// check of the draft it was made from.
#[derive(Clone)]
struct Restamped {
    blob: crate::core::id::BlobId,
    message_id: String,
    check: super::staged_send::DraftCheck,
}

/// Restamp the draft for a staged send: download it, set `Date` to `at` and
/// mint a fresh Message-ID under its author's domain, and upload the result.
/// `None` when the draft goes out as stored (DKIM-signed). Nothing here
/// writes an Email, so every failure is safe to retry.
async fn restamp_draft(
    mail: &MailAccount,
    draft: &Email,
    at: jiff::Timestamp,
    from: &bifrost_types::Address,
    scope: ErrorScope,
) -> Result<Option<Restamped>, AccountError> {
    const OP: AccountOperation = AccountOperation::DraftSend;
    let blob = draft.blob_id().ok_or_else(|| {
        invalid_draft_send_input(
            scope.clone(),
            "The server did not return the stored draft's message.",
        )
    })?;
    let raw = mail
        .client()
        .download(&crate::blob::BlobRef::new(mail.id().clone(), blob.clone()))
        .await
        .map_err(to_acct_err(OP))?;
    let message_id = bifrost_mime::generate_message_id(&[from]);
    let bytes = match super::staged_send::restamped(&raw, at, &message_id) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(super::staged_send::StampRefusal::Render(error)) => {
            return Err(error
                .into_builder()
                .operation(OP)
                .protocol(bifrost_types::Protocol::Jmap)
                .try_build()
                .expect("valid restamp refusal"));
        }
        Err(super::staged_send::StampRefusal::Malformed(detail)) => {
            return Err(invalid_draft_send_input(scope, detail));
        }
    };
    let upload = mail
        .upload(bytes, Some("message/rfc822"))
        .await
        .map_err(to_acct_err(OP))?;
    Ok(Some(Restamped {
        blob: upload.blob_id,
        message_id,
        check: super::staged_send::DraftCheck::of(&raw),
    }))
}

/// Only a correlated pending row for this Email can prove a future release.
/// None means the row itself was unavailable, so leave a held copy alone.
async fn waits_for_its_time(
    account: &SubmissionAccount,
    submission: &crate::email_submission::EmailSubmissionId,
    staging: &EmailId,
) -> Option<bool> {
    let rows = account
        .call(crate::email_submission::EmailSubmissionGet::new().ids([submission.clone()]))
        .await
        .ok()?;
    match rows.answer(submission, |row| row.id() == Some(submission)) {
        crate::core::answer::IdAnswer::Ok(row) if row.email_id() == Some(staging) => {
            match row.undo_status()? {
                UndoStatus::Pending => Some(
                    row.send_at()
                        .is_some_and(|at| at > jiff::Timestamp::now().as_second()),
                ),
                UndoStatus::Canceled | UndoStatus::Final => Some(false),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Finish a send another call (or an earlier attempt of this one) already
/// submitted from the draft's staging Email: retire the draft if it is still
/// there, and report the send. `submission` is `None` when the server no
/// longer lists it and the staging Email itself says that it was accepted
/// (`staged_send::Fate::Accepted`). A receipt states acceptance and nothing
/// later, so it is as true then: another client may have cancelled the send
/// since, as it may after any receipt. What that send asked for is read from the
/// staging Email, never from this call's arguments: one that declined its
/// Sent copy is reported so, and removed when no schedule needs it. Otherwise
/// this call filed nothing, so the Sent copy is what the staging Email's
/// current mailboxes show, and an unreadable or unfiled one is unconfirmed,
/// never claimed.
async fn complete_staged_send(
    mail: &MailAccount,
    submission_account: &SubmissionAccount,
    draft_id: &EmailId,
    staging: &EmailId,
    check: Option<&super::staged_send::DraftCheck>,
    submission: Option<&crate::email_submission::EmailSubmissionId>,
) -> bifrost_types::SendReceipt {
    use bifrost_types::{SentCopy, StagingAction, StagingEmail, StagingOutcome};
    let email = ObjectId(mail.public_id(staging.as_str()));
    let roles = role_mailboxes(
        mail,
        &[FolderRole::Sent, FolderRole::Drafts],
        AccountOperation::DraftSend,
    )
    .await;
    let row = match mail
        .call(EmailGet::new().ids([staging.clone()]).properties([
            EmailProperty::Id,
            EmailProperty::Keywords,
            EmailProperty::MailboxIds,
        ]))
        .await
    {
        Ok(read) => read
            .into_list()
            .into_iter()
            .find(|email| email.id() == Some(staging)),
        Err(_) => None,
    };
    let declined = row.as_ref().is_some_and(super::held_send::carries_hold);
    // An Outlook user expects to be able to stop the earlier schedule,
    // even on a replay asking to send now. Only the original submission
    // can prove a future release. If it disappeared or the read failed,
    // acknowledge acceptance without promising a handle or retrying.
    let waiting = match submission {
        Some(id) => waits_for_its_time(submission_account, id, staging).await,
        None => None,
    };
    let scheduled = waiting == Some(true);
    let schedule = submission.filter(|_| scheduled);
    // An unread role listing is not an account without a Drafts role: the
    // cleanup it would steer is reported as not run.
    let (roles, source_draft) = match roles {
        Ok(roles) => {
            let drafts = roles.get(&FolderRole::Drafts);
            let source = retire_source(mail, draft_id, Some(staging), check, drafts).await;
            (roles, source)
        }
        Err(error) => {
            let outcome = StagingOutcome::NotAttempted;
            let source = source_left(mail, draft_id, outcome, &error.to_string());
            (Default::default(), Some(source))
        }
    };
    let drafts = roles.get(&FolderRole::Drafts);
    let source_retired = source_draft.is_none();
    let finish = |receipt: bifrost_types::SendReceipt| match source_draft {
        Some(leftover) => receipt.with_source_draft(leftover),
        None => receipt,
    };
    let id = match schedule {
        Some(submission) => scheduled_ref(Some(submission.as_str()), Some(&email), |native| {
            mail.public_id(native)
        }),
        None => bifrost_types::SubmissionRef::Message(email.clone()),
    };
    if declined {
        let done = match drafts {
            _ if scheduled => receipt(id, SentCopy::NotRequested, None),
            Some(_) if source_retired && waiting.is_none() => {
                receipt(id, SentCopy::NotRequested, Some(unconfirmed_since(email)))
            }
            Some(drafts) if source_retired => declined_receipt(
                super::declined::Accepted {
                    mail,
                    owner: submission_account,
                    email: staging,
                    drafts,
                    submission,
                    own: false,
                    status: None,
                    created_at: None,
                    may_be_unheld: false,
                    held_at: None,
                }
                .settle()
                .await,
                email,
            ),
            _ => receipt(
                id,
                SentCopy::NotRequested,
                Some(kept_as_evidence(Some(email))),
            ),
        };
        return finish(done);
    }
    let filed = match (&row, roles.get(&FolderRole::Sent)) {
        (Some(row), Some(sent)) => row.mailbox_ids().contains(&sent),
        _ => false,
    };
    let (sent_copy, staging_record) = if filed {
        (
            SentCopy::Filed {
                id: Some(email.clone()),
            },
            None,
        )
    } else {
        let detail = bifrost_types::Warning::user_safe(
            bifrost_types::WarningKind::OperatorAttentionNeeded,
            if scheduled {
                "Message scheduled earlier, but its copy was not confirmed in Sent; it may remain in Drafts."
            } else {
                "Message accepted for sending earlier, but its copy was not confirmed in Sent; it may remain in Drafts."
            },
        );
        (
            SentCopy::Uncertain {
                detail: detail.clone(),
            },
            Some(StagingEmail::new(
                Some(email),
                StagingAction::FileToSent,
                StagingOutcome::Unconfirmed,
                detail,
            )),
        )
    };
    finish(receipt(id, sent_copy, staging_record))
}

fn invalid_draft_send_input(scope: ErrorScope, detail: &str) -> AccountError {
    bifrost_types::AccountErrorBuilder::new(bifrost_types::PrimaryCause::Request(
        bifrost_types::RequestCause::Malformed {
            detail: bifrost_types::DiagnosticText::user_safe(detail),
        },
    ))
    .operation(AccountOperation::DraftSend)
    .protocol(bifrost_types::Protocol::Jmap)
    .scope(scope)
    .try_build()
    .expect("valid draft preflight refusal")
}

/// The top-level header block of a raw message, parsed once. Split by
/// bifrost-mime's shared splitter, the one IMAP submission uses, so both
/// providers judge the same header block of the same bytes.
pub(super) fn raw_header_block(raw: &[u8]) -> bifrost_mime::HeaderMap {
    bifrost_mime::HeaderMap::parse(bifrost_mime::split_header_block(raw).header)
}

/// The addresses of one field of a raw message, as [`header_addresses`].
#[cfg(test)]
pub(super) fn raw_header_addresses(raw: &[u8], field: &str) -> Option<Vec<String>> {
    header_addresses(&raw_header_block(raw), field)
}

/// The addresses of one address field (`from`, `sender`) of a raw message,
/// or `None` when the field is absent or any mailbox in it fails to parse:
/// a partial list is not evidence that an identity covers the message.
pub(super) fn header_addresses(
    headers: &bifrost_mime::HeaderMap,
    field: &str,
) -> Option<Vec<String>> {
    let addresses = headers.addresses_checked(field).ok()?;
    (!addresses.is_empty()).then(|| {
        addresses
            .into_iter()
            .map(|address| address.address)
            .collect()
    })
}

// The draft records its From address. Resolve an exact identity, or a
// permitted wildcard for its domain, without switching to another sender:
// unlike a compose send, a saved draft's author has no default fallback.
fn draft_sending_identity(
    identities: &IdentityListing,
    from: &str,
) -> Result<JmapIdentityId, AccountError> {
    let matched =
        covering_identity(&identities.rows, &[from]).map(|row| JmapIdentityId::new(row.id.clone()));
    matched.ok_or_else(|| {
        crate::sync::error::unsupported_error(
            AccountOperation::DraftSend,
            None,
            bifrost_types::UnsupportedReason::IdentitySelection,
            "the draft From address has no sending identity on this account",
        )
    })
}

fn submission_address_from_compose(address: &bifrost_types::Address) -> SubmissionAddress {
    SubmissionAddress::new(address.address.clone())
}

/// Cancel a scheduled JMAP submission by id: `EmailSubmission/set`
/// update setting `undoStatus: canceled`.
pub(crate) fn cancel_scheduled_send(
    submission_account: SubmissionAccount,
    handle: bifrost_types::ScheduledSendHandle,
) -> AccountFuture<Result<CancelSendReceipt, AccountError>> {
    Box::pin(async move {
        let native =
            submission_account.family_wire(&handle.0, AccountOperation::CancelScheduledSend)?;
        let submission_id = crate::email_submission::EmailSubmissionId::from(native);
        match cancel_pending(&submission_account, &submission_id, &handle).await {
            GuardedCancel::Answered(outcome) => outcome,
            GuardedCancel::Unavailable(authority) => {
                cancel_plainly(&submission_account, &submission_id, &handle, authority).await
            }
        }
        .map(CancelSendReceipt::Withdrawn)
    })
}

/// Withdraw a submission whose schedule could not be read and claimed first.
/// The update has no guard, so stopping the send depends on nothing else.
///
/// The row is read in the same request, just before it. If it was pending
/// then, under the very state the update started from, this update is what
/// stopped the message. Nothing can have replaced the submission by then, and
/// the Email is returned to Drafts after all. A row that was already canceled
/// proves nothing: a reschedule may have canceled it and sent the message.
async fn cancel_plainly(
    submission_account: &SubmissionAccount,
    submission_id: &crate::email_submission::EmailSubmissionId,
    handle: &bifrost_types::ScheduledSendHandle,
    authority: super::schedule_claim::Authority,
) -> Result<DraftRestoration, AccountError> {
    const OP: AccountOperation = AccountOperation::CancelScheduledSend;
    let cancel = || {
        let mut set = EmailSubmissionSet::new();
        set.update(submission_id.clone())
            .undo_status(UndoStatus::Canceled);
        set
    };
    let mail = submission_account
        .view::<crate::core::capability::Mail>()
        .ok();
    let mut batch = submission_account.build();
    // Checked against the request's own session snapshot, so a refresh that
    // withdrew Submission after routing still keeps it off the wire.
    // Without Mail there is no Email to return.
    let mut read = match &mail {
        Some(_) => Some(
            batch
                .call_as(
                    crate::email_submission::EmailSubmissionGet::new().ids([submission_id.clone()]),
                )
                .map_err(to_acct_err(OP))?,
        ),
        None => None,
    };
    let set = match batch.call_as(cancel()) {
        // A server that takes one call at a time still stops the send.
        Err(crate::Error::RequestCallLimit { .. }) if read.is_some() => {
            read = None;
            batch = submission_account.build();
            batch.call_as(cancel())
        }
        set => set,
    }
    .map_err(to_acct_err(OP))?;
    let mut response = batch.send().await.map_err(to_acct_err(OP))?;
    let before = read.and_then(|read| {
        let rows = response.get(&read).ok()?;
        match rows.answer(submission_id, |row| row.id() == Some(submission_id)) {
            crate::core::answer::IdAnswer::Ok(row)
                if matches!(row.undo_status(), Some(UndoStatus::Pending)) =>
            {
                Some((rows.state().clone(), row.email_id()?.clone()))
            }
            _ => None,
        }
    });
    let mut set_response = response.get(&set).map_err(to_acct_err(OP))?;
    let withdrawn_at = set_response.new_state().cloned();
    let withdrawn = before.and_then(|(state, email)| {
        (!state.as_str().is_empty() && set_response.old_state() == Some(&state)).then_some(email)
    });
    // A correlated `updated` is success, an already-canceled submission the
    // server accepts as a no-op included. A per-id refusal names the
    // submission: gone (`notFound`) or too late (`cannotUnsend`).
    let scope = ErrorScope::Submission {
        id: ObjectId(handle.0.clone()),
    };
    set_response
        .updated(submission_id)
        .map_err(crate::sync::error::withdraw_answer_error(OP, scope))?;
    let (Some(email), Some(mail)) = (withdrawn, mail) else {
        return Ok(DraftRestoration::NotAttempted);
    };
    Ok(super::schedule_claim::finish_unclaimed(
        submission_account,
        &mail,
        &email,
        submission_id,
        withdrawn_at.as_ref(),
        authority,
        OP,
    )
    .await)
}

/// How [`cancel_pending`] ended.
pub(super) enum GuardedCancel {
    Answered(Result<DraftRestoration, AccountError>),
    /// Preflight could not find a pending row and read its Email, or its
    /// state kept moving. Nothing was withdrawn. The authority is over a
    /// claim that may have been left on the Email.
    Unavailable(super::schedule_claim::Authority),
}

/// Cancel a pending schedule and return its Email to Drafts: an Outlook user
/// who cancels a scheduled send finds the message back in Drafts. The Email is
/// claimed first (`schedule_claim`), under a read older than the one showing
/// the row pending, and the cancel is guarded by the EmailSubmission state of
/// that second read. A rival cancel or reschedule that withdrew the row first
/// answers `stateMismatch`, and the fresh read no longer sees a pending row.
/// The restore follows the confirmed withdrawal, and the queue sweep finishes
/// it after a crash.
///
/// Stopping the send comes first: when the Email cannot be claimed the cancel
/// still goes out. The Email is then restored only where nothing else can
/// have acted on the message in between. The draft a restamped Email was sent
/// in place of is the one door that could: until it is gone, a repeated
/// `draft_send` of it may submit the message again once this row is canceled.
/// So it is retired before the cancel, while the pending row still proves the
/// send, or the Email stays as it is.
///
/// Where preflight fails, [`cancel_plainly`] still stops the send. A
/// confirmed withdrawal succeeds when
/// restoration is refused or unconfirmed, so the user can see that the
/// scheduled send stopped without being invited to cancel it again.
pub(super) async fn cancel_pending(
    submission_account: &SubmissionAccount,
    submission_id: &crate::email_submission::EmailSubmissionId,
    handle: &bifrost_types::ScheduledSendHandle,
) -> GuardedCancel {
    use super::schedule_claim::{self, Authority, Installed, Phase};
    const OP: AccountOperation = AccountOperation::CancelScheduledSend;
    let answered = GuardedCancel::Answered;
    let unavailable =
        |authority: Option<Authority>| GuardedCancel::Unavailable(authority.unwrap_or_default());
    let Ok(mail) = submission_account.view::<crate::core::capability::Mail>() else {
        return unavailable(None);
    };
    let email_id = {
        let read = submission_account
            .call(crate::email_submission::EmailSubmissionGet::new().ids([submission_id.clone()]))
            .await;
        let row = read.as_ref().ok().and_then(|read| {
            match read.answer(submission_id, |row| row.id() == Some(submission_id)) {
                crate::core::answer::IdAnswer::Ok(row)
                    if matches!(row.undo_status(), Some(UndoStatus::Pending)) =>
                {
                    row.email_id()
                }
                _ => None,
            }
        });
        match row {
            Some(email_id) => email_id.clone(),
            None => return unavailable(None),
        }
    };
    let mut claims_left = CANCEL_CLAIM_ATTEMPTS;
    let mut cancels_left = RESCHEDULE_CANCEL_ATTEMPTS;
    let mut authority: Option<Authority> = None;
    loop {
        let Ok(Some(seen)) = schedule_claim::read(&mail, &email_id).await else {
            return unavailable(authority);
        };
        let Ok(Some(state)) =
            schedule_claim::pending_state(submission_account, submission_id, &email_id).await
        else {
            return unavailable(authority);
        };
        let held = seen.hold.is_some();
        // An attempt before this one left its claim, and its cancel is proven
        // not applied.
        let claimed = authority.as_ref().is_some_and(|own| own.holds(&seen));
        if !claimed {
            authority = None;
        }
        if !claimed && seen.cancellable(submission_id) {
            let installed = if claims_left == 0 {
                Installed::Moved
            } else {
                claims_left -= 1;
                match schedule_claim::install(&mail, &seen, Phase::Cancelling, submission_id, OP)
                    .await
                {
                    Ok(installed) => installed,
                    Err(error) => return answered(Err(error)),
                }
            };
            authority = Some(match installed {
                Installed::Claimed(authority) => authority,
                Installed::Moved if claims_left > 0 => continue,
                unclaimed => {
                    let mut authority = match unclaimed {
                        Installed::Refused(_, authority) => authority,
                        _ => Authority::default(),
                    }
                    .and_existing(&seen);
                    authority.unclaimed =
                        source_settled(&mail, submission_account, submission_id, seen).await;
                    authority
                }
            });
        }
        let mut cancel = EmailSubmissionSet::new().if_in_state(state);
        cancel
            .update(submission_id.clone())
            .undo_status(UndoStatus::Canceled);
        let mut batch = submission_account.build();
        let call = match batch.call_as(cancel) {
            Ok(call) => call,
            Err(error) => return answered(Err(to_acct_err(OP)(error))),
        };
        let mut response = match batch.send().await {
            Ok(response) => response,
            Err(error) => return answered(Err(to_acct_err(OP)(error))),
        };
        let refused = match response.get(&call) {
            Ok(mut set_response) => set_response.updated(submission_id).map(drop).err(),
            Err(error) if crate::sync::error::is_state_mismatch(&error) => {
                cancels_left -= 1;
                if cancels_left == 0 {
                    return unavailable(authority);
                }
                continue;
            }
            Err(error) => Some(error),
        };
        if let Some(error) = refused {
            // The user can still move or cancel a send that was not stopped.
            if proves_not_created(&error)
                && let Some(authority) = &authority
            {
                schedule_claim::release_unwithdrawn(
                    submission_account,
                    &mail,
                    &email_id,
                    submission_id,
                    authority,
                )
                .await;
            }
            let scope = ErrorScope::Submission {
                id: ObjectId(handle.0.clone()),
            };
            return answered(Err(crate::sync::error::withdraw_answer_error(OP, scope)(
                error,
            )));
        }
        return answered(Ok(match &authority {
            Some(authority) => {
                schedule_claim::finish(submission_account, &mail, &email_id, authority, OP).await
            }
            None if held => DraftRestoration::NotAttempted,
            None => DraftRestoration::Unconfirmed,
        }));
    }
}

/// Exact-state claims a cancel tries before it goes out without one.
const CANCEL_CLAIM_ATTEMPTS: u32 = 3;

/// Whether no draft is left behind the Email of a schedule about to be
/// canceled without a claim, retiring the one there is. Each round reads the
/// Email, then that the schedule is still pending, then the draft.
async fn source_settled(
    mail: &MailAccount,
    submission_account: &SubmissionAccount,
    submission: &crate::email_submission::EmailSubmissionId,
    mut seen: super::schedule_claim::Scheduled,
) -> bool {
    use super::schedule_claim;
    use super::staged_send::{Settled, Source, settle_source, source_of};
    for _ in 0..CANCEL_CLAIM_ATTEMPTS {
        match source_of(mail, &seen.links, &seen.id) {
            // No door links an existing Email to a draft.
            Source::Itself => return true,
            Source::Draft(..) => {}
            // There is a draft and nothing says which: it cannot be ruled out.
            Source::Unproven => return false,
        }
        if !matches!(
            schedule_claim::pending_state(submission_account, submission, &seen.id).await,
            Ok(Some(_))
        ) {
            return false;
        }
        let drafts = match &seen.hold {
            Some(hold) => Some(hold.drafts.clone()),
            None => match role_mailboxes(
                mail,
                &[FolderRole::Drafts],
                AccountOperation::CancelScheduledSend,
            )
            .await
            {
                Ok(mut roles) => roles.remove(&FolderRole::Drafts),
                Err(_) => return false,
            },
        };
        let mut lost = schedule_claim::Lost::default();
        let drafts = drafts.as_ref();
        match settle_source(mail, &seen.links, &seen.id, drafts, &seen.state, &mut lost).await {
            Settled::Clear => return true,
            Settled::Moved => {}
            Settled::Stays | Settled::Unproven => return false,
        }
        let Ok(Some(now)) = schedule_claim::read(mail, &seen.id).await else {
            return false;
        };
        seen = now;
    }
    false
}

/// Reschedule a scheduled JMAP submission. JMAP has no in-place
/// reschedule: cancel the existing submission and create a new one
/// referencing the same `emailId` with the new `holduntil`. Returns the
/// new submission id.
pub(crate) fn reschedule_send(
    submission_account: SubmissionAccount,
    max_delayed_send: usize,
    handle: bifrost_types::ScheduledSendHandle,
    scheduled: SystemTime,
) -> AccountFuture<Result<bifrost_types::ScheduledSendHandle, AccountError>> {
    Box::pin(async move {
        let window = std::time::Duration::from_secs(max_delayed_send as u64);
        // The shared validator stamps no JMAP operation; label the refusal
        // as the reschedule it is.
        let validate = || {
            bifrost_types::validate_scheduled(scheduled, Some(window)).map_err(|error| {
                error
                    .into_builder()
                    .operation(AccountOperation::RescheduleSend)
                    .protocol(bifrost_types::Protocol::Jmap)
                    .try_build()
                    .expect("valid reschedule time refusal")
            })
        };
        validate()?;
        // Refuse before cancelling the existing scheduled send.
        let hold_until =
            checked_timestamp(scheduled, AccountOperation::RescheduleSend)?.to_string();

        let native = submission_account.family_wire(&handle.0, AccountOperation::RescheduleSend)?;
        let submission_id = crate::email_submission::EmailSubmissionId::new(native);
        let public_submission_id = submission_account.public_id(native);
        let submission_scope = ErrorScope::Submission {
            id: ObjectId(public_submission_id.clone()),
        };
        let mail_account = submission_account
            .view::<crate::core::capability::Mail>()
            .map_err(to_acct_err(AccountOperation::RescheduleSend))?;

        // The cancel leg carries its own record: a lone `Cancelled` primary on
        // the original submission, `Blocking`, nothing committed and no
        // replacement attempted. The record's projection adds dedupe only for
        // Created or Submitted effects, so an unanswered cancel reconciles as
        // check-the-submission, not as the operation's dedupe advice: an
        // enterprise user whose reschedule lost its answer expects the client
        // to look at the scheduled send, and there is no duplicate to find.
        let cancel_record = |(error, application): (AccountError, Application)| {
            // A cancel that certainly did not land leaves nothing to record.
            if application != Application::Uncertain {
                return error;
            }
            let record = PartialCommitBuilder::new(PrimaryLeg::new(
                StepEffect::Cancelled,
                submission_targets(Some(&public_submission_id)),
                StepReplay::Blocking,
                application,
            ));
            finish_partial(error, record)
        };
        // The leaf, and whether the leg is proven not applied.
        let cancel_failure = |error: crate::Error| {
            let pair = reschedule_leg_error(error);
            let proven = pair.1 == Application::NotApplied;
            (cancel_record(pair), proven)
        };
        // Two reschedules of one send must not both replace it, or the
        // message goes out twice. Each attempt reads the submission, requires
        // it still pending, and cancels guarded by `ifInState` with that
        // read's EmailSubmission state: whichever caller cancels first moves
        // the state, so the other's cancel answers `stateMismatch` (a
        // method-level refusal, so provably not applied) and its fresh read
        // sees `canceled` and refuses. Unrelated submission traffic also
        // moves the state; a bounded number of fresh reads absorbs that.
        let mut attempts_left = RESCHEDULE_CANCEL_ATTEMPTS;
        let (preflight, canceled_state, mut authority) = loop {
            attempts_left -= 1;
            let preflight = reschedule_preflight(
                &submission_account,
                &mail_account,
                &submission_id,
                &submission_scope,
                &hold_until,
            )
            .await?;
            // A slow preflight must not cancel the old schedule for a time
            // that has already passed; refuse while it is still queued. Once
            // the cancel is confirmed the replacement is attempted whatever
            // the clock says, since dropping it would leave nothing queued.
            validate()?;
            // The Email is claimed BEFORE the cancel: from the cancel until
            // the replacement no pending row names it, and the claim is the
            // only thing the other doors can see (`schedule_claim`). A server
            // that refuses the claim leaves the schedule as it was. A moved
            // Email state wrote nothing, and the attempt starts over.
            let authority = match super::schedule_claim::install(
                &mail_account,
                &preflight.email,
                super::schedule_claim::Phase::Withdrawing,
                &submission_id,
                AccountOperation::RescheduleSend,
            )
            .await?
            {
                super::schedule_claim::Installed::Claimed(authority) => authority,
                super::schedule_claim::Installed::Refused(error, _) => {
                    return Err(*error);
                }
                super::schedule_claim::Installed::Moved if attempts_left > 0 => continue,
                super::schedule_claim::Installed::Moved => {
                    return Err(crate::sync::error::reschedule_intent_conflict(
                        submission_scope.clone(),
                        false,
                    ));
                }
            };
            // Claiming took a write: the old schedule is not given up for a
            // time that passed meanwhile.
            if let Err(error) = validate() {
                super::schedule_claim::release_unwithdrawn(
                    &submission_account,
                    &mail_account,
                    &preflight.email_id,
                    &submission_id,
                    &authority,
                )
                .await;
                return Err(error);
            }
            let mut cancel = EmailSubmissionSet::new().if_in_state(preflight.state.clone());
            cancel
                .update(submission_id.clone())
                .undo_status(UndoStatus::Canceled);
            // Ok(None): a `stateMismatch` with attempts left. Err carries
            // the leaf and whether the cancel is proven not applied.
            let cancelled = async {
                let mut batch = submission_account.build();
                // Building the call sends nothing.
                let call = batch
                    .call(cancel)
                    .map_err(|error| (cancel_failure(error).0, true))?;
                let mut response = batch.send().await.map_err(cancel_failure)?;
                let mut cancel_response = match response.get(&call) {
                    Ok(response) => response,
                    Err(error)
                        if attempts_left > 0 && crate::sync::error::is_state_mismatch(&error) =>
                    {
                        return Ok(None);
                    }
                    Err(error) => return Err(cancel_failure(error)),
                };
                // A per-id refusal proves the cancel did not land and
                // nothing was replaced; it is classified as the cancel door
                // classifies it. Anything else keeps the leg's
                // uncertain-cancel record.
                cancel_response
                    .updated(&submission_id)
                    .map_err(|error| match error {
                        error @ crate::Error::Set(_) => (
                            crate::sync::error::withdraw_answer_error(
                                AccountOperation::RescheduleSend,
                                submission_scope.clone(),
                            )(error),
                            true,
                        ),
                        error => cancel_failure(error),
                    })?;
                Ok(Some(cancel_response.new_state().cloned()))
            }
            .await;
            let canceled_state = match cancelled {
                Ok(Some(state)) => state,
                Ok(None) | Err((_, true)) => {
                    // Proven not withdrawn by this call. The claim is
                    // released only while the original still reads pending
                    // or final; withdrawn by someone else or gone, it is
                    // left for recovery.
                    super::schedule_claim::release_unwithdrawn(
                        &submission_account,
                        &mail_account,
                        &preflight.email_id,
                        &submission_id,
                        &authority,
                    )
                    .await;
                    match cancelled {
                        Err((error, _)) => return Err(error),
                        _ => continue,
                    }
                }
                Err((error, false)) => return Err(error),
            };
            break (preflight, canceled_state, authority);
        };
        let ReschedulePreflight {
            identity_id,
            email_id,
            mail_from,
            rcpt_to,
            ..
        } = preflight;

        // The replacement create's application follows `reschedule_leg_error`
        // alone (a `notCreated` refusal or a proven HTTP refusal such as a
        // 429 or 501 is `NotApplied`, a gateway 5xx `Uncertain`); a second
        // status-only classifier here would re-raise the proven refusals it
        // lowered. The confirmed cancel is a committed `Cancelled` step.
        //
        // Whether any create attempt of this call may have been applied. Only
        // while none can may a failure return the Email to Drafts: an Outlook
        // user whose reschedule failed after the original was withdrawn
        // expects to find the message there to send again.
        let maybe_dispatched = std::sync::atomic::AtomicBool::new(false);
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        let unreplaced = |error: AccountError, application: Application| {
            if application == Application::Uncertain {
                maybe_dispatched.store(true, relaxed);
            }
            let mut record = PartialCommitBuilder::new(PrimaryLeg::new(
                StepEffect::Submitted,
                submission_targets(None),
                StepReplay::Blocking,
                application,
            ));
            record.committed(
                StepEffect::Cancelled,
                submission_targets(Some(&public_submission_id)),
                StepReplay::Blocking,
            );
            finish_partial(error, record)
        };
        let replacement_error = |error: crate::Error| {
            let (error, application) = reschedule_leg_error(error);
            unreplaced(error, application)
        };
        // A read or a claim between the cancel and the replacement sent
        // nothing: the cancel stands committed and no replacement exists. Its
        // record has no replacement leg, since a dropped answer to a read
        // would contradict one declared not applied.
        let lookup_error = |error: crate::Error| {
            let error = to_acct_err(AccountOperation::RescheduleSend)(error)
                .into_builder()
                .idempotency_override(true)
                .try_build()
                .expect("valid replacement lookup error");
            let mut record =
                PartialCommitBuilder::new(PrimaryLeg::effectless(StepTargets::unknown()));
            record.committed(
                StepEffect::Cancelled,
                submission_targets(Some(&public_submission_id)),
                StepReplay::Blocking,
            );
            finish_partial(error, record)
        };
        // Once the old submission is canceled, nothing on the server stops
        // another door from submitting the same Email: a `draft_send` of it
        // (its `$draft` survived a failed Sent move) passes its eligibility
        // query, which skips canceled submissions. Replacing unguarded would
        // then send the message twice. So every replacement is preceded by
        // that same query (is the Email pending or final in another
        // submission?) and created under `ifInState` with an EmailSubmission
        // state read no later than the query: the cancel's own `newState`
        // first, a fresh read after a `stateMismatch`. A rival found is
        // reported, never replaced over; a rival landing after the query
        // moves the state and its mismatch re-runs the query. Unrelated
        // submission traffic also moves the state, and a bounded number of
        // attempts absorbs it (each takes a new claim, so none can land
        // unnoticed later); exhausting them surfaces the mismatch with
        // the canceled schedule recorded and no replacement created (the
        // write behind the last mismatch may itself be a rival send, so the
        // error claims nothing about what is queued). An unguarded fallback
        // was rejected: an Outlook user told the reschedule failed can look
        // and reschedule again, while a duplicate sent to customers cannot
        // be taken back. Limit: duplicates are prevented while the rival's
        // submission stays observable; a server that discards a submission
        // once relayed (RFC 8621 lets a plain relay do so) can hide a rival
        // immediate send from the query, the same limit `draft_send` has.
        let replaced = async {
            let mut guard = canceled_state;
            let mut attempts_left = RESCHEDULE_REPLACE_ATTEMPTS;
            let new_submission = loop {
                attempts_left -= 1;
                let state = match guard.take() {
                    Some(state) => state,
                    None => submission_account
                        .call(
                            crate::email_submission::EmailSubmissionGet::new()
                                .ids(Vec::<crate::email_submission::EmailSubmissionId>::new()),
                        )
                        .await
                        .map_err(lookup_error)?
                        .state()
                        .clone(),
                };
                if super::draft_update::email_submitted(&submission_account, &email_id)
                    .await
                    .map_err(lookup_error)?
                {
                    return Err(unreplaced(
                        crate::sync::error::reschedule_rival_submitted(submission_scope.clone()),
                        Application::NotApplied,
                    ));
                }
                // The claim of this one attempt. Losing the last one means
                // the cancel door, recovery or an explicit abandonment took
                // the withdrawn Email over; nothing may be sent.
                let next = super::schedule_claim::next_dispatch()
                    .map_err(|error| unreplaced(error, Application::NotApplied))?;
                if !super::schedule_claim::dispatch(&mail_account, &email_id, &mut authority, &next)
                    .await
                    .map_err(lookup_error)?
                {
                    return Err(unreplaced(
                        crate::sync::error::reschedule_intent_conflict(
                            submission_scope.clone(),
                            true,
                        ),
                        Application::NotApplied,
                    ));
                }
                let mut set = EmailSubmissionSet::new().if_in_state(state);
                {
                    let submit = set.create_with_id(SUBMISSION_CREATE_ID);
                    submit.identity_id(identity_id.clone());
                    submit.email_id(email_id.clone());
                    submit.envelope(mail_from.clone(), rcpt_to.clone());
                }
                // Asks for `createdIds`, as the send doors do: its `submit0`
                // entry can name the replacement the create answer left out.
                let mut request = submission_account.build();
                request.created_ids = Some(std::collections::HashMap::new());
                let call = request.call(set).map_err(replacement_error)?;
                let mut response = request.send().await.map_err(replacement_error)?;
                let listed = response.created_id(SUBMISSION_CREATE_ID);
                let mut set_response = match response.get(&call) {
                    Ok(response) => response,
                    // A mismatch the map contradicts may have queued this
                    // attempt: it is never retried into a second submission.
                    Err(error)
                        if attempts_left > 0
                            && crate::sync::error::is_state_mismatch(&error)
                            && !refusal_contradicted(&error, &listed) =>
                    {
                        continue;
                    }
                    Err(error) if refusal_contradicted(&error, &listed) => {
                        return Err(unreplaced(
                            crate::sync::error::submission_refusal_contradicted(
                                AccountOperation::RescheduleSend,
                            ),
                            Application::Uncertain,
                        ));
                    }
                    Err(error) => return Err(replacement_error(error)),
                };
                let created = set_response
                    .created(SUBMISSION_CREATE_ID)
                    .map_err(|error| {
                        if refusal_contradicted(&error, &listed) {
                            unreplaced(
                                crate::sync::error::submission_refusal_contradicted(
                                    AccountOperation::RescheduleSend,
                                ),
                                Application::Uncertain,
                            )
                        } else {
                            replacement_error(error)
                        }
                    })?;
                // Accepted: from here on the replacement's own pending row
                // protects the Email. Released by a guarded write of its own,
                // never a patch riding the create (`schedule_claim`).
                maybe_dispatched.store(true, relaxed);
                let new_id = named_submission(&created, listed)
                    .map(crate::email_submission::EmailSubmissionId::new);
                let carrier = new_id.as_ref().map_or(
                    super::held_send::Carrier::Accepted,
                    super::held_send::Carrier::named,
                );
                super::schedule_claim::release_dispatched(
                    &mail_account,
                    &email_id,
                    &authority,
                    &carrier,
                )
                .await;
                break new_id;
            };
            let new_id = new_submission
                .ok_or_else(|| {
                    crate::sync::error::created_id_unusable(
                        AccountOperation::RescheduleSend,
                        "EmailSubmission/set",
                    )
                })
                .map_err(|error| {
                    let mut record =
                        PartialCommitBuilder::new(PrimaryLeg::effectless(StepTargets::unknown()));
                    record.committed(
                        StepEffect::Cancelled,
                        submission_targets(Some(&public_submission_id)),
                        StepReplay::Blocking,
                    );
                    record.committed(
                        StepEffect::Submitted,
                        submission_targets(None),
                        StepReplay::Blocking,
                    );
                    finish_partial(error, record)
                })?;
            Ok(bifrost_types::ScheduledSendHandle(
                submission_account.public_id(new_id.as_str()),
            ))
        }
        .await;
        if replaced.is_err() && !maybe_dispatched.load(relaxed) {
            // The error already records the withdrawn schedule; returning the
            // Email to Drafts is best effort on top of it, and what cannot be
            // finished here is left to the queue sweep.
            let _ = super::schedule_claim::finish(
                &submission_account,
                &mail_account,
                &email_id,
                &authority,
                AccountOperation::RescheduleSend,
            )
            .await;
        }
        replaced
    })
}

/// Guarded submission attempts a `draft_send` makes before surfacing a
/// `stateMismatch`.
const DRAFT_SEND_ATTEMPTS: u32 = 3;

/// Guarded cancel attempts a reschedule makes before surfacing a
/// `stateMismatch` as a concurrency conflict.
const RESCHEDULE_CANCEL_ATTEMPTS: u32 = 3;

/// Guarded replacement creates a reschedule makes after its cancel before
/// surfacing a `stateMismatch`.
const RESCHEDULE_REPLACE_ATTEMPTS: u32 = 3;

/// What one reschedule attempt read before it may cancel.
struct ReschedulePreflight {
    state: crate::core::id::ObjectState<crate::email_submission::EmailSubmission>,
    /// The Email as read before `state`: the reschedule's claim is installed
    /// under this read.
    email: super::schedule_claim::Scheduled,
    identity_id: JmapIdentityId,
    email_id: EmailId,
    mail_from: SubmissionAddress,
    rcpt_to: Vec<SubmissionAddress>,
}

/// Read and validate everything a reschedule replays, before any write.
///
/// Nothing has been written yet, so a failed or unanswered read is safe to
/// retry even though `RescheduleSend` itself is not: every error here carries
/// an idempotent override.
async fn reschedule_preflight(
    submission_account: &SubmissionAccount,
    mail_account: &MailAccount,
    submission_id: &crate::email_submission::EmailSubmissionId,
    submission_scope: &ErrorScope,
    hold_until: &str,
) -> Result<ReschedulePreflight, AccountError> {
    // The per-id answer carries the object's scope; a whole-call failure does
    // not, since an HTTP 404 from an endpoint or proxy is no statement about
    // the submission or Email and must not read as its deletion.
    let read_error = |scope: Option<ErrorScope>| {
        move |error: crate::Error| {
            let error = match &scope {
                Some(scope) => crate::sync::error::scoped_answer_error(
                    AccountOperation::RescheduleSend,
                    scope.clone(),
                )(error),
                None => answer_error(AccountOperation::RescheduleSend)(error),
            };
            error
                .into_builder()
                .idempotency_override(true)
                .try_build()
                .expect("valid reschedule preflight error")
        }
    };
    // The row is correlated to the requested id before anything is written:
    // an unrelated row would otherwise have its Email scheduled in place of
    // the user's, and a silent, duplicated or contradictory answer proves
    // nothing about the schedule being canceled.
    let submission_response = submission_account
        .call(crate::email_submission::EmailSubmissionGet::new().ids([submission_id.clone()]))
        .await
        .map_err(read_error(None))?;
    let existing = match submission_response.answer(submission_id, |submission| {
        submission.id() == Some(submission_id)
    }) {
        crate::core::answer::IdAnswer::NotFound(_) => {
            return Err(reschedule_not_found(submission_scope.clone()));
        }
        answer => answer
            .into_result(submission_id.as_str(), submission_response.answer_context)
            .map_err(read_error(Some(submission_scope.clone())))?,
    };
    // Only a pending submission is a schedule that can move. `final` was
    // already sent and `canceled` was withdrawn, typically by a concurrent
    // reschedule that holds the replacement: either way the handle no
    // longer names a scheduled send, which the user sees as gone. A row
    // without a readable status proves nothing and is refused before any
    // write.
    match existing.undo_status() {
        Some(UndoStatus::Pending) => {}
        Some(UndoStatus::Final | UndoStatus::Canceled) => {
            return Err(reschedule_not_found(submission_scope.clone()));
        }
        _ => {
            return Err(reschedule_missing_field(
                "the scheduled submission has no readable undoStatus",
            ));
        }
    }
    let email_id = existing
        .email_id()
        .cloned()
        .ok_or_else(|| reschedule_missing_field("the scheduled submission has no emailId"))?;
    // An Outlook user moving the send time expects the same sending identity
    // and delivery options, so the replacement repeats the original's
    // identity and envelope and changes only the hold. RFC 8621 gives
    // `identityId` no default on create, so a row without one cannot be
    // replayed faithfully: refuse while the original is still queued.
    let identity_id = existing
        .identity_id()
        .filter(|identity| !identity.as_str().is_empty())
        .cloned()
        .ok_or_else(|| reschedule_missing_field("the scheduled submission has no identityId"))?;
    let mail_from = existing
        .mail_from()
        .ok_or_else(|| reschedule_missing_field("the scheduled submission has no envelope"))?
        .rescheduled_mail_from(hold_until.to_owned());
    let rcpt_to = existing.rcpt_to().unwrap_or(&[]).to_vec();
    if rcpt_to.is_empty() {
        return Err(reschedule_missing_field(
            "the scheduled submission has no envelope recipients",
        ));
    }

    // A schedule's Email can be removed by another client (a schedule that
    // declined its Sent copy keeps it held, `held_send`, rather than
    // destroying it at submission). Confirm the source still exists before
    // canceling anything, so a replacement cannot fail on a missing email
    // after the original schedule has been canceled.
    //
    // The message is still queued, so "not found" would tell the user a
    // pending send is gone. It is refused as unsupported on the submission
    // instead: an enterprise user moving a send time must learn the message
    // will still go out as scheduled and can still be canceled, only not
    // moved. JMAP keeps no copy of a submitted message outside its Email, so
    // nothing else can be resubmitted.
    let email_scope = ErrorScope::Message {
        id: ObjectId(mail_account.public_id(email_id.as_str())),
    };
    let email_response = mail_account
        .call(
            EmailGet::new()
                .ids([email_id.clone()])
                .properties(super::held_send::hold_properties()),
        )
        .await
        .map_err(read_error(None))?;
    let email = match email_response.answer(&email_id, |email| email.id() == Some(&email_id)) {
        crate::core::answer::IdAnswer::NotFound(_) => {
            return Err(crate::sync::error::unsupported_error(
                AccountOperation::RescheduleSend,
                Some(submission_scope.clone()),
                bifrost_types::UnsupportedReason::RequestShape,
                "The scheduled message is still queued. Its source is unavailable, so it cannot \
                 be rescheduled. You can still request cancellation.",
            ));
        }
        answer => answer
            .into_result(email_id.as_str(), email_response.answer_context)
            .map_err(read_error(Some(email_scope.clone())))?,
    };
    if !email.has_keywords() {
        return Err(read_error(Some(email_scope))(
            crate::Error::MissingResponseField("Email/get.keywords"),
        ));
    }
    let email_state = email_response.state().clone();
    if email_state.as_str().is_empty() {
        return Err(read_error(Some(email_scope))(
            crate::Error::MissingResponseField("Email/get.state"),
        ));
    }
    let email = super::schedule_claim::Scheduled::of(email, &email_id, email_state);
    // Visible conflicting intent leaves the user's original time intact.
    if !email.reschedulable(submission_id) {
        return Err(crate::sync::error::reschedule_intent_conflict(
            submission_scope.clone(),
            false,
        ));
    }
    // Read once more, after the Email: a claim must not name a submission
    // that was withdrawn before the read it is installed under.
    let state = super::schedule_claim::pending_state(submission_account, submission_id, &email_id)
        .await
        .map_err(read_error(Some(submission_scope.clone())))?
        .ok_or_else(|| reschedule_not_found(submission_scope.clone()))?;
    // A resend can share its Email with an earlier final submission.
    // The replacement check would refuse it. An Outlook user expects a
    // failed time change to leave the original queued. Require the target
    // alone, under the submission state read BEFORE this query, so a new
    // rival also invalidates the guarded cancel.
    let found = super::draft_update::live_submissions(submission_account, &email_id, 2)
        .await
        .map_err(read_error(None))?;
    if found.ids().iter().any(|id| id != submission_id) {
        return Err(crate::sync::error::reschedule_intent_conflict(
            submission_scope.clone(),
            false,
        ));
    }
    if state.as_str().is_empty()
        || found.position() != 0
        || found.limit() == Some(0)
        || found.ids().len() != 1
        || found.total() != Some(1)
    {
        return Err(read_error(None)(crate::Error::MissingResponseField(
            "a complete EmailSubmission/query listing the pending submission alone",
        )));
    }
    Ok(ReschedulePreflight {
        state,
        email,
        identity_id,
        email_id,
        mail_from,
        rcpt_to,
    })
}

/// Foreign (shared/delegate) submission context selected by the account
/// layer. `mail` already targets the foreign JMAP account.
pub(crate) struct ForeignSubmission {
    pub(crate) mode: bifrost_types::SendAs,
    /// The authenticated user's own address as discovered (configured login
    /// address, then the Principal's), spelling kept. The session username
    /// is not one: RFC 8620 makes it a credential name, which need not be
    /// the user's mailbox even when it looks like an address.
    pub(crate) self_address: Option<bifrost_types::Address>,
    /// The user's personal submission account, read for the delegate when
    /// discovery found no own address.
    pub(crate) personal: Option<SubmissionAccount>,
    /// Corroboration for that read: the session username, counted only
    /// where it is the address of exactly one personal identity.
    pub(crate) hints: Vec<String>,
}

/// The `OnBehalfOf` delegate, named in Sender. An Outlook user sending on
/// behalf of a shared mailbox expects the recipient to see the delegation,
/// so it is never silently dropped: the discovered own address, else the
/// personal account's default identity (the one the username hint names, or
/// its one mailbox; bearer credentials on a server without Principals leave
/// nothing else), else the send is refused before any write.
async fn on_behalf_delegate(
    foreign: ForeignSubmission,
) -> Result<bifrost_types::Address, AccountError> {
    if let Some(address) = foreign.self_address {
        return Ok(address);
    }
    if let Some(personal) = foreign.personal {
        let listing = sending_identities(&personal, AccountOperation::Send, None).await?;
        let hints = foreign.hints.iter().map(String::as_str).collect::<Vec<_>>();
        let hinted = super::settings::default_identity(&listing, &hints)
            .ok()
            .filter(|_| !hints.is_empty())
            .and_then(SendingIdentity::concrete_address);
        if let Some(address) = hinted.or_else(|| super::settings::sole_concrete_mailbox(&listing)) {
            return Ok(address);
        }
    }
    Err(crate::sync::error::unsupported_error(
        AccountOperation::Send,
        None,
        bifrost_types::UnsupportedReason::IdentitySelection,
        "the signed-in user's own address is unknown, so the message cannot name them as \
         the sender on behalf of the mailbox",
    ))
}

#[cfg(test)]
mod submission_status_tests {
    use super::*;

    #[test]
    fn immediate_submission_uses_wire_refusal_evidence() {
        for (status, reported, uncertain) in
            [(501, 501, false), (501, 503, false), (503, 501, true)]
        {
            let transport = crate::core::transport::TransportError::from_net(
                bifrost_net::Error::RetryBudgetExhausted {
                    final_response: Some(bifrost_net::FinalResponse {
                        status: http::StatusCode::from_u16(status).unwrap(),
                        headers: http::header::HeaderMap::new(),
                        body: serde_json::to_vec(&serde_json::json!({
                            "type": "urn:ietf:params:jmap:error:notRequest",
                            "status": reported,
                        }))
                        .unwrap()
                        .into(),
                        retry_after: None,
                    }),
                    retry_after_history: vec![],
                    stop_reason: bifrost_net::RetryStopReason::AttemptBudget,
                },
            );
            let failure = crate::Error::from(transport);
            assert!(matches!(failure, crate::Error::Problem { .. }));
            let error = send_boundary_error(AccountOperation::Send, None)(failure);
            assert_eq!(error.partial_commit().is_some(), uncertain, "HTTP {status}");
            if let Some(record) = error.partial_commit() {
                assert_eq!(record.primary().application, Application::Uncertain);
            }
        }
    }

    #[test]
    fn decoded_http_5xx_leaves_submission_uncertain() {
        for (status, uncertain) in [
            (http::StatusCode::INTERNAL_SERVER_ERROR, true),
            (http::StatusCode::FORBIDDEN, false),
        ] {
            let details = serde_json::json!({
                "type": "about:blank",
                "status": status.as_u16(),
            });
            let transport = crate::core::transport::TransportError::with_body(
                status,
                serde_json::to_vec(&details).unwrap(),
            );
            let failure = crate::Error::from(transport);
            assert!(matches!(failure, crate::Error::Problem { .. }));
            let error = send_boundary_error(
                AccountOperation::DraftSend,
                Some(EmailId::new("draft")),
            )(failure);
            if uncertain {
                let record = error.partial_commit().unwrap();
                assert_eq!(record.primary().effect, Some(StepEffect::Submitted));
                assert_eq!(record.primary().application, Application::Uncertain);
            } else {
                assert!(error.partial_commit().is_none());
            }
        }
    }
}
