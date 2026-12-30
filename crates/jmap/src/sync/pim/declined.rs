//! What becomes of the Email of an accepted send that declined its Sent copy.
//!
//! An Outlook user who declines the copy expects the message gone from
//! Drafts once it went out. They also expect to find a message they stopped
//! in the Outbox. RFC 8621 lets a server report an immediate send as pending
//! for as long as it may still be stopped, so removing its Email on
//! acceptance would leave a cancel nothing to give back. The send doors
//! therefore submit such an Email held (`held_send`), and after acceptance
//! this module does what the submission's status permits:
//!
//! | Submission | Email |
//! |---|---|
//! | Final | Removed: destroyed in Drafts alone, else taken out of Drafts |
//! | Pending | Stays held, its hold naming this submission. The queue sweep removes it once final, a cancel returns it to Drafts |
//! | Canceled | Stays held for the cancel to return, or for the sweep if the hold could name the submission (below) |
//! | Not readable | Stays held |
//!
//! A submission the server answers `notFound` for counts as final only when
//! the EmailSubmission state is still the one its create produced. RFC 8621
//! lets a relay keep no record at all, and then nothing can cancel it. Under
//! any other state another client may have canceled it and destroyed the
//! record, and the message would be lost.
//!
//! The hold is put on, or completed, here where the request could not do it:
//! a stored draft's submission is known only now, its own patch may have been
//! refused, and a server that repaired a raw import answers a blob the digest
//! does not match. Such a write names the submission as the carrier of the
//! message, so it is made like a claim: under an Email read that is older
//! than the read showing the submission pending. A reschedule by another
//! client claims the Email before it cancels, so a write that is too late
//! loses its guard.
//!
//! A canceled submission is named only if no claim can have come before the
//! hold either: the Email state is still the one its create or import left,
//! or the patch of the submission started from that state, or for a stored
//! draft from the one the draft was read at, and nothing moved the state since.
//! Otherwise a reschedule may already have replaced it, and the hold keeps an
//! unknown carrier.
//!
//! A staging Email whose draft could not be retired is what proves the send,
//! whether or not it keeps a Sent copy, and it may have to do so after the
//! server dropped the submission (`staged_send`). [`Accepted::record`] names
//! the submission on it, by the same rules.

use super::held_send::{Carrier, Standing, remove_sent, standing};
use super::retire::{NotRetired, Retired};
use super::schedule_claim::{Scheduled, read};
use super::staged_send::DraftCheck;
use super::submission::write_leg_error;
use super::{MailAccount, SubmissionAccount};
use crate::core::id::ObjectState;
use crate::email::{Email, EmailId};
use crate::email_submission::{EmailSubmission, EmailSubmissionGet, EmailSubmissionId, UndoStatus};
use crate::mailbox::MailboxId;
use crate::sync::error::is_state_mismatch;
use bifrost_types::{AccountOperation, Application, StagingOutcome};

const ATTEMPTS: u32 = 3;

/// An accepted send whose Email the send door named.
pub(super) struct Accepted<'a> {
    pub(super) mail: &'a MailAccount,
    pub(super) owner: &'a SubmissionAccount,
    pub(super) email: &'a EmailId,
    pub(super) drafts: &'a MailboxId,
    /// `None` when the server named none.
    pub(super) submission: Option<&'a EmailSubmissionId>,
    /// Whether `submission` is what this door's own create answered with, and
    /// not one a query found, which may be another client's.
    pub(super) own: bool,
    /// The `undoStatus` its create answered with.
    pub(super) status: Option<UndoStatus>,
    /// The EmailSubmission state its create produced.
    pub(super) created_at: Option<&'a ObjectState<EmailSubmission>>,
    /// Whether the Email may be without the hold keyword: the patch that was
    /// to hold it did not confirm. Otherwise an Email without one was given
    /// back to the user meanwhile and is not touched.
    pub(super) may_be_unheld: bool,
    /// The Email state at which the submission was accepted, when nothing can
    /// have claimed the Email before: that of its create or import, or the one
    /// the submission's patch left when it started from that state, or for a
    /// stored draft from the one the draft was read at.
    pub(super) held_at: Option<&'a ObjectState<Email>>,
}

/// How the Email was left.
#[derive(Debug)]
pub(super) enum Disposed {
    Removed(Retired),
    /// Its send may still be stopped, or that is not known.
    Held,
    /// The send was cancelled already, and the Email waits to be returned.
    Cancelled,
    Left(NotRetired),
}

enum Fate {
    Final,
    Pending(EmailSubmissionId),
    Canceled(EmailSubmissionId),
    Unknown,
}

fn left(outcome: StagingOutcome, detail: impl std::fmt::Display) -> Disposed {
    Disposed::Left(NotRetired::new(outcome, detail))
}

impl Accepted<'_> {
    async fn fate(&self) -> Fate {
        if self.status == Some(UndoStatus::Final) {
            return Fate::Final;
        }
        let Some(id) = self.submission else {
            return Fate::Unknown;
        };
        let Ok(rows) = self
            .owner
            .call(EmailSubmissionGet::new().ids([id.clone()]))
            .await
        else {
            return Fate::Unknown;
        };
        match rows.answer(id, |row| row.id() == Some(id)) {
            crate::core::answer::IdAnswer::Ok(row) => match row.undo_status() {
                Some(UndoStatus::Final) => Fate::Final,
                Some(UndoStatus::Pending) => Fate::Pending(id.clone()),
                Some(UndoStatus::Canceled) => Fate::Canceled(id.clone()),
                _ => Fate::Unknown,
            },
            crate::core::answer::IdAnswer::NotFound(_)
                if self
                    .created_at
                    .is_some_and(|state| !state.as_str().is_empty() && state == rows.state()) =>
            {
                Fate::Final
            }
            _ => Fate::Unknown,
        }
    }

    /// Whether an Email with no verified hold is still this send's.
    fn owns_unverified(&self, seen: &Scheduled) -> bool {
        seen.carries_hold || self.may_be_unheld
    }

    /// Settle the Email. Every write is guarded by the state of a read older
    /// than the evidence for it.
    pub(super) async fn settle(&self) -> Disposed {
        let mut last = None;
        for _ in 0..ATTEMPTS {
            let seen = match read(self.mail, self.email).await {
                Ok(Some(seen)) => seen,
                Ok(None) => return Disposed::Removed(Retired::Gone),
                // Behind an unanswered write the outcome is still that write's.
                Err(error) => {
                    return last.unwrap_or_else(|| left(StagingOutcome::NotAttempted, error));
                }
            };
            let written = match self.fate().await {
                Fate::Unknown if seen.carries_hold => return Disposed::Held,
                Fate::Unknown => {
                    return left(
                        StagingOutcome::NotAttempted,
                        "the server did not say whether the send is final",
                    );
                }
                Fate::Canceled(submission) => {
                    if self.held_at == Some(&seen.state) && seen.is_free() {
                        let carrier = Carrier::named(&submission);
                        // Best effort: without it the hold stays for the
                        // explicit release.
                        let _ = match &seen.hold {
                            Some(hold) if hold.carrier == Carrier::Unknown => {
                                seen.release(self.mail, &carrier).await
                            }
                            None if seen.carries_hold => {
                                seen.hold(self.mail, self.drafts, &carrier).await
                            }
                            _ => Ok(()),
                        };
                    }
                    // One another client is rescheduling, or did, goes out.
                    // Its claim precedes the cancel and ends after the
                    // replacement, so one of these two reads shows it.
                    if !matches!(read(self.mail, self.email).await, Ok(Some(now)) if now.is_free())
                    {
                        return Disposed::Held;
                    }
                    return match super::draft_update::email_submitted(self.owner, self.email).await
                    {
                        Ok(false) => Disposed::Cancelled,
                        _ => Disposed::Held,
                    };
                }
                Fate::Pending(submission) => {
                    let carrier = if self.own {
                        Carrier::named(&submission)
                    } else {
                        Carrier::Accepted
                    };
                    let written = match &seen.hold {
                        _ if !seen.is_free() => return Disposed::Held,
                        Some(hold) if hold.carrier != Carrier::Unknown => return Disposed::Held,
                        Some(_) => seen.release(self.mail, &carrier).await,
                        None if self.owns_unverified(&seen) => {
                            seen.hold(self.mail, self.drafts, &carrier).await
                        }
                        None => return taken_back(),
                    };
                    written.map(|()| Disposed::Held)
                }
                Fate::Final => {
                    if !seen.is_free() {
                        return left(
                            StagingOutcome::NotAttempted,
                            "a cancel or a reschedule is settling the Email",
                        );
                    }
                    let ours = match (&seen.hold, self.submission) {
                        (Some(hold), Some(submission)) => hold.carrier.admits(submission),
                        (Some(hold), None) => !matches!(hold.carrier, Carrier::Named(_)),
                        (None, _) => self.owns_unverified(&seen),
                    };
                    if !ours {
                        return taken_back();
                    }
                    if !seen.has_mailboxes() {
                        return left(StagingOutcome::NotAttempted, "Email/get gave no mailboxIds");
                    }
                    // None listed: a relay that keeps no record.
                    match standing(self.owner, self.email).await {
                        Ok(Standing::Final | Standing::Unlisted) => {}
                        Ok(Standing::Waiting) => return Disposed::Held,
                        Err(error) => return left(StagingOutcome::NotAttempted, error),
                    }
                    remove_sent(self.mail, &seen, self.drafts)
                        .await
                        .map(Disposed::Removed)
                }
            };
            match written {
                Ok(disposed) => return disposed,
                Err(crate::Error::Set(error))
                    if matches!(error.error_type(), crate::core::set::SetErrorType::NotFound) =>
                {
                    return Disposed::Removed(Retired::Gone);
                }
                Err(error) if is_state_mismatch(&error) => {
                    last = Some(left(StagingOutcome::Refused, error));
                }
                Err(error) => {
                    let detail = error.to_string();
                    let (_, application) = write_leg_error(error, AccountOperation::DraftSend);
                    if application != Application::Uncertain {
                        return left(StagingOutcome::Refused, detail);
                    }
                    last = Some(left(StagingOutcome::Unconfirmed, detail));
                }
            }
        }
        last.expect("every attempt that did not return recorded its failure")
    }

    /// Make the staging Email say for good that it was sent in place of
    /// `draft`, which could not be retired and has `check`, and name the submission where that
    /// is proven. Best effort: without it the submission says so for as long
    /// as the server lists it, and the marker of its own patch after that.
    pub(super) async fn record(&self, draft: &EmailId, check: &DraftCheck) {
        for _ in 0..ATTEMPTS {
            let Ok(Some(seen)) = read(self.mail, self.email).await else {
                return;
            };
            if !seen.is_free() || matches!(seen.carrier, Carrier::Named(_)) {
                return;
            }
            // A claim ended on this hold, so the submission may be replaced.
            if seen.hold.is_some() && seen.carrier == Carrier::Accepted {
                return;
            }
            let carrier = match self.fate().await {
                // A final submission is never canceled or replaced any more.
                Fate::Final => self.submission.map(Carrier::named),
                Fate::Pending(submission) => Some(Carrier::named(&submission)),
                Fate::Canceled(submission) if self.held_at == Some(&seen.state) => {
                    Some(Carrier::named(&submission))
                }
                _ => None,
            }
            .unwrap_or(Carrier::Accepted);
            if carrier == seen.carrier {
                return;
            }
            let written = if seen.hold.is_some() {
                seen.release(self.mail, &carrier).await
            } else if !seen.carries_hold
                && super::staged_send::stands_for(self.mail, &seen.links, draft, Some(check))
            {
                let marker = super::staged_send::accepted_keyword(check, &carrier);
                seen.write(self.mail, |patch| seen.put_marker(patch, &marker))
                    .await
            } else {
                return;
            };
            match written {
                Err(error) if is_state_mismatch(&error) => {}
                _ => return,
            }
        }
    }
}

fn taken_back() -> Disposed {
    left(
        StagingOutcome::NotAttempted,
        "the Email was given another purpose since it was sent",
    )
}
