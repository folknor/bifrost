//! Taking an Email out of Drafts once a send was accepted.
//!
//! `draft_send` leaves an Email behind that must stop being a draft: the
//! draft a restamped staging Email replaced (`staged_send`), or the Email of
//! a send that declined its Sent copy (`declined`, `held_send`). An Outlook
//! user expects a sent message never to linger in Drafts, and never to lose
//! a message they filed in another folder. JMAP keeps one Email in several
//! mailboxes, so destroying it would take every filing with it.
//!
//! The rule, one place for all of them: an Email whose ONLY mailbox is the
//! Drafts-role mailbox is destroyed; any other one leaves Drafts, loses
//! `$draft` and gains [`CONSUMED_KEYWORD`], keeping its other mailboxes. With
//! no Drafts mailbox known nothing is destroyed.
//!
//! Why no more than that has to be checked: RFC 8621 section 4.6 makes
//! everything but `mailboxIds` and `keywords` immutable, so a read of those
//! two and a write under `ifInState` of that read cover every change another
//! client can make. Each attempt reads and decides again. An unconfirmed
//! write is retried the same way: the next read shows whether it landed.
//!
//! Callers retire an Email only on evidence that its message was accepted
//! for submission. For a draft behind a payload that evidence is the payload
//! itself, and it can go: another client cancels the send, and the next door
//! to touch the draft removes the payload as a leftover. Retiring the draft
//! after that would destroy the last copy of a message that was never sent.
//! So the draft is retired only at an Email state at which the payload still
//! stands for it. The doors that remove a payload do that only at a state at
//! which the draft is still one (`staged_send::settle_stagings`), and of the
//! two only one can win. And the draft must be the one the payload was made
//! from, which its id alone does not say (`staged_send::DraftCheck`).

use super::MailAccount;
use super::staged_send::DraftCheck;
use super::submission::write_leg_error;
use crate::core::id::ObjectState;
use crate::email::keyword::Keyword;
use crate::email::{DRAFT_KEYWORD, Email, EmailGet, EmailId, EmailPatch, EmailSet, Property};
use crate::mailbox::MailboxId;
use crate::sync::error::is_state_mismatch;
use crate::sync::mail_set::{Guard, execute};
use bifrost_types::{AccountOperation, Application, StagingOutcome};

/// Marks an Email whose draft lifecycle ended with a send. `$draft` alone
/// cannot say so: a flag write from a stale view can put it back, and the
/// submission that would refuse a second send may name the staging Email
/// rather than this one. Every draft door refuses a consumed Email, and no
/// caller flag write can remove the marker (the namespace is reserved).
pub(super) use bifrost_types::compose::draft_markers::CONSUMED_KEYWORD;

const ATTEMPTS: u32 = 3;

pub(super) fn is_consumed(email: &Email) -> bool {
    has_keyword(email, CONSUMED_KEYWORD)
}

fn has_keyword(email: &Email, wanted: &str) -> bool {
    email
        .keywords()
        .iter()
        .any(|keyword| keyword.eq_ignore_ascii_case(wanted))
}

/// Whether the Drafts mailbox is provably the only one holding the Email.
/// An answer without `mailboxIds` proves nothing.
pub(super) fn only_in(email: &Email, drafts: &MailboxId) -> bool {
    matches!(email.mailbox_ids()[..], [only] if only == drafts)
}

/// Patch an Email out of Drafts, ending its draft lifecycle and keeping
/// every other mailbox.
pub(super) fn unfile(patch: &mut EmailPatch, drafts: Option<&MailboxId>) {
    if let Some(drafts) = drafts {
        patch.mailbox_id(drafts, false);
    }
    let keyword = |text| Keyword::parse(text).expect("valid keyword");
    patch
        .keyword(&keyword(DRAFT_KEYWORD), false)
        .keyword(&keyword(CONSUMED_KEYWORD), true);
}

/// How a retirement ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Retired {
    /// The Email no longer exists.
    Gone,
    /// It is out of Drafts and stays in the other mailboxes it was filed in.
    Kept,
}

/// A retirement that did not finish. `outcome` is what is known about it and
/// `detail` the support-only reason.
#[derive(Debug)]
pub(super) struct NotRetired {
    pub(super) outcome: StagingOutcome,
    pub(super) detail: String,
}

impl NotRetired {
    pub(super) fn new(outcome: StagingOutcome, detail: impl std::fmt::Display) -> Self {
        Self {
            outcome,
            detail: detail.to_string(),
        }
    }
}

fn retirement_read(ids: impl IntoIterator<Item = EmailId>) -> EmailGet {
    EmailGet::new().ids(ids).properties([
        Property::Id,
        Property::BlobId,
        Property::Keywords,
        Property::MailboxIds,
    ])
}

/// The one write that takes a read Email out of Drafts (module doc).
async fn write(
    mail: &MailAccount,
    id: &EmailId,
    email: &Email,
    state: &ObjectState<Email>,
    drafts: Option<&MailboxId>,
) -> Result<Retired, crate::Error> {
    let destroy = drafts.is_some_and(|drafts| only_in(email, drafts));
    let member = drafts.filter(|drafts| email.mailbox_ids().contains(drafts));
    let mut response = execute(mail, Guard::Exact(state), || {
        let mut set = EmailSet::new();
        if destroy {
            return Ok(set.destroy([id.clone()]));
        }
        unfile(set.update(id.clone()), member);
        Ok(set)
    })
    .await?;
    if destroy {
        response.destroyed(id).map(|()| Retired::Gone)
    } else {
        response.updated(id).map(|_| Retired::Kept)
    }
}

/// Whether an Email already is what [`write`] makes of one filed elsewhere.
fn is_retired(email: &Email, drafts: Option<&MailboxId>) -> bool {
    !drafts.is_some_and(|drafts| email.mailbox_ids().contains(&drafts))
        && is_consumed(email)
        && !has_keyword(email, DRAFT_KEYWORD)
}

/// Whether a send still needs the Email.
pub(super) fn backs_schedule(email: &Email) -> bool {
    super::held_send::carries_hold(email) || !super::held_send::operation_markers(email).is_empty()
}

/// How one attempt at one Email state left a draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RetiredAt {
    /// It was no draft any more at that state, or its id belongs to another
    /// message.
    Already,
    /// It was retired, or the state had moved, or the write went unanswered:
    /// the caller reads its evidence again.
    Moved,
    /// It may still be a draft.
    Stays,
}

/// Retire the draft with `id` and `check` in one attempt, only while the account is still at the Email
/// state `at`: the state at which the caller read what entitles it to. Any
/// change since may have ended that, so the retries of [`retire`] are not for
/// it.
pub(super) async fn retire_at(
    mail: &MailAccount,
    id: &EmailId,
    check: &DraftCheck,
    drafts: Option<&MailboxId>,
    at: &ObjectState<Email>,
    lost: &mut super::schedule_claim::Lost,
) -> RetiredAt {
    let read = match mail.call(retirement_read([id.clone()])).await {
        Ok(read) => read,
        Err(error) => {
            lost.note(error);
            return RetiredAt::Stays;
        }
    };
    if read.state() != at {
        return RetiredAt::Moved;
    }
    let email = match read.answer(id, |email| email.id() == Some(id)) {
        crate::core::answer::IdAnswer::NotFound(_) => return RetiredAt::Already,
        answer => match answer.into_result(id.as_str(), read.answer_context) {
            Ok(email) => email,
            Err(_) => return RetiredAt::Stays,
        },
    };
    if !email.has_keywords() || email.mailbox_ids().is_empty() {
        return RetiredAt::Stays;
    }
    if is_retired(email, drafts) && !backs_schedule(email) {
        return RetiredAt::Already;
    }
    match super::staged_send::stored_message(mail, email.blob_id()).await {
        Ok(message) if DraftCheck::of(&message) == *check => {}
        // After a move to another server the id can be anyone's.
        Ok(_) => return RetiredAt::Already,
        Err(error) => {
            lost.note(error);
            return RetiredAt::Stays;
        }
    }
    if backs_schedule(email) {
        return RetiredAt::Stays;
    }
    let applied = match write(mail, id, email, at, drafts).await {
        Ok(_) => true,
        Err(crate::Error::Set(error))
            if matches!(error.error_type(), crate::core::set::SetErrorType::NotFound) =>
        {
            true
        }
        Err(error @ crate::Error::Set(_)) => {
            lost.note(error);
            false
        }
        Err(error) if is_state_mismatch(&error) => true,
        Err(error) => {
            let (error, application) = write_leg_error(error, AccountOperation::DraftSend);
            lost.keep(error);
            application == Application::Uncertain
        }
    };
    if applied {
        RetiredAt::Moved
    } else {
        RetiredAt::Stays
    }
}

/// Take the draft `id` out of Drafts, sent as `payload` (module doc).
/// The caller made `payload` from the draft or proved that it was, and `check`
/// is what the payload states about it. Neither changes, so only the payload's
/// markers are read again. `drafts` is the Drafts-role mailbox. A held Email, or one a scheduled-send
/// operation has marked, is left alone: a send may still need it.
pub(super) async fn retire(
    mail: &MailAccount,
    id: &EmailId,
    payload: &EmailId,
    check: Option<&DraftCheck>,
    drafts: Option<&MailboxId>,
) -> Result<Retired, NotRetired> {
    use super::staged_send::{link_keywords, stands_for};
    let mut last = None;
    for _ in 0..ATTEMPTS {
        let read = match mail
            .call(retirement_read([id.clone(), payload.clone()]))
            .await
        {
            Ok(read) => read,
            // Behind an unanswered write the outcome is still that write's.
            Err(error) => {
                return Err(
                    last.unwrap_or_else(|| NotRetired::new(StagingOutcome::NotAttempted, error))
                );
            }
        };
        let state = read.state().clone();
        let email = match read.answer(id, |email| email.id() == Some(id)) {
            crate::core::answer::IdAnswer::NotFound(_) => return Ok(Retired::Gone),
            answer => match answer.into_result(id.as_str(), read.answer_context) {
                Ok(email) => email,
                Err(error) => {
                    return Err(last
                        .unwrap_or_else(|| NotRetired::new(StagingOutcome::NotAttempted, error)));
                }
            },
        };
        if state.as_str().is_empty() || !email.has_keywords() || email.mailbox_ids().is_empty() {
            return Err(last.unwrap_or_else(|| {
                NotRetired::new(
                    StagingOutcome::NotAttempted,
                    "Email/get gave no state, keywords or mailboxIds",
                )
            }));
        }
        if backs_schedule(email) {
            return Err(NotRetired::new(
                StagingOutcome::NotAttempted,
                "the Email backs a scheduled send",
            ));
        }
        if is_retired(email, drafts) {
            return Ok(Retired::Kept);
        }
        if !matches!(
            read.answer(payload, |email| email.id() == Some(payload)),
            crate::core::answer::IdAnswer::Ok(payload)
                if stands_for(mail, &link_keywords(payload), id, check)
        ) {
            return Err(NotRetired::new(
                StagingOutcome::NotAttempted,
                "the Email sent in place of the draft no longer stands for it",
            ));
        }
        match write(mail, id, email, &state, drafts).await {
            Ok(retired) => return Ok(retired),
            Err(crate::Error::Set(error))
                if matches!(error.error_type(), crate::core::set::SetErrorType::NotFound) =>
            {
                return Ok(Retired::Gone);
            }
            Err(error) if is_state_mismatch(&error) => {
                last = Some(NotRetired::new(StagingOutcome::Refused, error));
            }
            Err(error) => {
                let detail = error.to_string();
                let (_, application) = write_leg_error(error, AccountOperation::DraftSend);
                if application != Application::Uncertain {
                    return Err(NotRetired::new(StagingOutcome::Refused, detail));
                }
                last = Some(NotRetired::new(StagingOutcome::Unconfirmed, detail));
            }
        }
    }
    Err(last.expect("every attempt that did not return recorded its failure"))
}
