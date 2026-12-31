//! The claim a cancel or a reschedule puts on the Email of a scheduled send,
//! and everything that ends one.
//!
//! Two kinds of Email back a schedule. A HELD one (`held_send`) declined its
//! Sent copy and waits in Drafts. A FILED one was moved to Sent when its
//! submission was created (`EmailPatch::submitted_to_sent`). Two user
//! expectations hold for both. An Outlook user who withdraws a scheduled
//! message finds it back in Drafts as ONE editable draft. And a message whose
//! send time is being moved is still a scheduled send: until that is settled
//! no other door may edit, move, send or destroy it.
//!
//! JMAP reschedules by cancel-then-create and has no guard spanning
//! EmailSubmission and Email, so between those writes no pending submission
//! names the Email. The claim is what the doors see instead, and what a later
//! process finishes from. It is one keyword naming its phase and a random
//! generation:
//!
//! | Phase | Keyword after `$bifrost-` | Meaning |
//! |---|---|---|
//! | Withdrawing | `withdrawing-<gen>-<hint>-<secs>` | A reschedule is about to cancel the submission `hint` names |
//! | Cancelling | `cancelling-<gen>-<hint>-<secs>` | The cancel door is about to |
//! | Withdrawn | `withdrawn-<gen>` | The submission was canceled, and nothing of this generation can still be sent |
//! | Dispatching | `dispatching-<gen>` | One replacement create of this generation may still land |
//!
//! `hint` is the first 16 hex digits of the SHA-256 of the submission id: ids
//! are case-sensitive and servers lowercase keywords, so the id itself cannot
//! ride in one. On a filed Email the claim stands beside
//! [`RESCHEDULING_KEYWORD`], fixed so recovery can find it with `hasKeyword`.
//! On a held Email it takes the place of the digest keyword and ends in
//! `-<digest>`: the hold stays verifiable, recovery finds it by the hold
//! keyword, and claiming never adds to the keywords of the Email, so a server
//! that limits them and took the hold takes the claim. Ending the claim
//! writes the digest keyword again with the submission that carries the
//! message from then on (`held_send::Carrier`). A filed staging Email states
//! the same in its accepted marker (`staged_send`). A claim takes the name
//! out of either, since the operation may replace that submission.
//!
//! The rules, for every caller:
//!
//! - **Every change to a claim is an explicit `Email/set` under the exact
//!   state of a read showing the claim it replaces.** Never a patch riding a
//!   submission (`onSuccessUpdateEmail`): the server runs that as a separate
//!   write with no such guard, so one delayed past a takeover would undo the
//!   newer claim.
//! - **A claim precedes the cancel**, so a server that refuses the write
//!   leaves the schedule as it was. It is installed under an Email read that
//!   is OLDER than a read showing the submission pending. Otherwise a cancel
//!   delayed between the two could overwrite the claim of a reschedule that
//!   canceled the submission first, and recovery would then restore an Email
//!   that reschedule is about to submit.
//! - **A generation dispatches at most once.** Each replacement attempt reads
//!   the submission state, proves that no pending or final submission names
//!   the Email, then swaps to a new dispatching generation, then creates
//!   guarded by that state. A submission seen beside a dispatching claim is
//!   therefore that replacement itself, or it moved the state its create is
//!   guarded by. Either way the create is settled, which is what lets the
//!   cancel door, a later reschedule and recovery take such a claim.
//! - **A claim that replaced a withdrawing or cancelling one is not released
//!   while the submission is pending.** The worker it was taken from may have
//!   a cancel in flight that its submission guard still admits. When that
//!   lands, the claim is all that says the withdrawal has to be finished.
//! - **The target of a claim is not its carrier.** Another client may have
//!   submitted the Email again, or moved the schedule itself, and the Email
//!   does not say which. So a claim that ends without withdrawing its target
//!   leaves that name only where the Email stated it before, and else none. A
//!   name comes from a create that answered, never from the one submission a
//!   query happens to list.
//! - **A confirmed withdrawal is recorded first.** [`finish`] turns the claim
//!   to withdrawn before anything that can fail, because the server may purge
//!   the canceled submission that was the other proof of it.
//!
//! [`finish`] is the one way a withdrawn schedule ends, for the cancel door,
//! a failed reschedule and recovery alike. It retires the draft a restamped
//! Email was sent in place of (`staged_send`) before it returns that Email to
//! Drafts, so a cancel never leaves two drafts of one message. A draft that
//! cannot be retired leaves the claim for recovery, and until then both
//! Emails refuse to be sent.
//!
//! A filed Email is returned to Drafts only while it is a member of the Sent
//! mailbox without `$draft`. Placement is a heuristic, not provenance: a
//! client resubmitting an old Sent message whose first submission was purged
//! would get it back as a draft. No provenance marker is kept, because
//! schedules other clients filed have none and their users expect the same.
//! An Email outside Sent (another client's resend of a received message, a
//! copy the user archived) keeps its placement, except a staging Email still
//! in Drafts: bifrost made it for submission, and its move to Sent failed.
//!
//! Recovery is the sweep ([`sweep`]) of `Account::settle_sends` and of the
//! scheduled-queue listing. A withdrawing
//! claim gets one hour before anyone but the cancel door takes it. A
//! dispatching claim with no submission beside it is never cleared on its
//! own: the replacement may have gone out and been purged. The user can end
//! one ([`abandon`]). A crash between a cancel and the next write is
//! recovered only while the server retains the canceled submission. A
//! non-bifrost client submitting the Email between the last submission read
//! and the guarded write is outside the fence.
//!
//! The sweep also finishes a withdrawal nobody claimed, for a HELD Email
//! whose carrier was canceled: another client canceled it, or a cancel here
//! could not claim it. It claims the Email as withdrawn first, so the draft
//! behind it is protected like in any other. A FILED Email canceled by
//! another client is not looked for. Nothing says that bifrost filed it, and
//! a message lying in Sent beside only a canceled submission is also what a
//! reschedule by any client leaves on a server that drops completed
//! submissions: moving that one back would take a sent message out of Sent
//! and invite a second send. An Outlook user expects the client in which they
//! canceled to show where the message went, and the message lies in Sent for
//! it to move, where a hold is bifrost's own and no other client knows it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

use super::draft_update::email_submitted;
use super::held_send::{Carrier, Hold};
use super::staged_send::{Settled, settle_source};
use super::{MailAccount, SubmissionAccount};
use crate::core::id::ObjectState;
use crate::email::keyword::Keyword;
use crate::email::{DRAFT_KEYWORD, Email, EmailGet, EmailId, EmailPatch, EmailSet};
use crate::email_submission::{EmailSubmission, EmailSubmissionGet, EmailSubmissionId, UndoStatus};
use crate::mailbox::MailboxId;
use crate::sync::error::is_state_mismatch;
use crate::sync::mail_set::{Guard, execute};
use bifrost_types::{AbandonedClaim, AccountOperation, DraftRestoration, FolderRole};

use bifrost_types::compose::draft_markers::{
    CANCELLING_PREFIX, DISPATCHING_PREFIX, RESCHEDULING_KEYWORD, WITHDRAWING_PREFIX,
    WITHDRAWN_PREFIX,
};

/// How long a claim whose worker may still be running is left to it.
const LEASE_SECONDS: u64 = 3600;

/// Exact-state attempts before a moving Email state is given up on. The guard
/// is the account-wide Email state, so unrelated mail arriving refuses it.
const ATTEMPTS: u32 = 3;

/// Reads one [`finish`] makes: recording the withdrawal, retiring the source
/// draft and restoring each take one, and a moved state repeats one.
const FINISH_READS: u32 = 3 + ATTEMPTS;

/// Emails one recovery pass visits.
const SWEEP_LIMIT: usize = 64;

/// Pages of the submissions naming one Email that recovery reads.
const ORIGINAL_LOOKUP_PAGES: usize = 16;

fn keyword(text: &str) -> Keyword {
    Keyword::parse(text).expect("a bifrost marker is a valid keyword")
}

fn rescheduling_keyword() -> Keyword {
    keyword(RESCHEDULING_KEYWORD)
}

/// The first 16 lowercase hex digits of the SHA-256 of a submission id.
pub(super) fn submission_hint(id: &EmailSubmissionId) -> String {
    use sha2::Digest;
    use std::fmt::Write;
    let digest = sha2::Sha256::digest(id.as_str().as_bytes());
    let mut hint = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(hint, "{byte:02x}");
    }
    hint
}

fn unix_seconds() -> Option<u64> {
    Some(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Withdrawing,
    Cancelling,
    Withdrawn,
    Dispatching,
}

impl Phase {
    const ALL: [Self; 4] = [
        Self::Withdrawing,
        Self::Cancelling,
        Self::Withdrawn,
        Self::Dispatching,
    ];

    fn prefix(self) -> &'static str {
        match self {
            Self::Withdrawing => WITHDRAWING_PREFIX,
            Self::Cancelling => CANCELLING_PREFIX,
            Self::Withdrawn => WITHDRAWN_PREFIX,
            Self::Dispatching => DISPATCHING_PREFIX,
        }
    }
}

/// A claim, as minted or as read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Claim {
    phase: Phase,
    generation: String,
    /// The submission a withdrawing or cancelling claim is about to cancel.
    hint: Option<String>,
    minted: Option<u64>,
    /// The hold digest a claim on a held Email carries.
    pub(super) digest: Option<String>,
}

fn lower_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Claim {
    fn mint(
        phase: Phase,
        original: Option<&EmailSubmissionId>,
        operation: AccountOperation,
    ) -> Result<Self, bifrost_types::AccountError> {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).map_err(|_| {
            crate::sync::error::internal_runtime_failure(
                operation,
                "scheduled-send entropy unavailable",
            )
        })?;
        let minted = original
            .map(|_| {
                unix_seconds().ok_or_else(|| {
                    crate::sync::error::internal_runtime_failure(
                        operation,
                        "scheduled-send clock predates Unix epoch",
                    )
                })
            })
            .transpose()?;
        Ok(Self {
            phase,
            generation: format!("{:016x}", u64::from_be_bytes(bytes)),
            hint: original.map(submission_hint),
            minted,
            digest: None,
        })
    }

    /// The claim a keyword spells. `withdrawn-<gen>-<secs>` is the form
    /// bifrost 0.2 left on held Emails, beside a separate digest keyword.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let phase = Phase::ALL
            .into_iter()
            .find(|phase| text.starts_with(phase.prefix()))?;
        let mut parts: Vec<_> = text[phase.prefix().len()..].split('-').collect();
        let digest = parts
            .pop_if(|last| lower_hex(last, 64))
            .map(ToOwned::to_owned);
        let seconds = |text: &str| text.parse::<u64>().ok();
        let (generation, hint, minted) = match (phase, &parts[..], &digest) {
            (Phase::Withdrawing | Phase::Cancelling, [generation, hint, minted], _)
                if lower_hex(hint, 16) =>
            {
                (generation, Some((*hint).to_owned()), Some(seconds(minted)?))
            }
            (Phase::Withdrawn, [generation, minted], None) => {
                (generation, None, Some(seconds(minted)?))
            }
            (Phase::Withdrawn | Phase::Dispatching, [generation], _) => (generation, None, None),
            _ => return None,
        };
        lower_hex(generation, 16).then(|| Self {
            phase,
            generation: (*generation).to_owned(),
            hint,
            minted,
            digest,
        })
    }

    /// The keyword this claim is written as, on a held Email with `digest`.
    fn keyword(&self, digest: Option<&str>) -> Keyword {
        let mut text = format!("{}{}", self.phase.prefix(), self.generation);
        if let (Some(hint), Some(minted)) = (&self.hint, self.minted) {
            text.push_str(&format!("-{hint}-{minted}"));
        }
        if let Some(digest) = digest {
            text.push_str(&format!("-{digest}"));
        }
        keyword(&text)
    }

    fn withdrawn(&self) -> Self {
        Self {
            phase: Phase::Withdrawn,
            generation: self.generation.clone(),
            hint: None,
            minted: None,
            digest: None,
        }
    }

    fn names(&self, submission: &EmailSubmissionId) -> bool {
        self.hint.as_deref() == Some(submission_hint(submission).as_str())
    }

    /// Whether the worker of a dated claim has had its time.
    fn expired(&self) -> bool {
        self.minted.is_none_or(|minted| {
            unix_seconds().is_some_and(|now| now.saturating_sub(minted) > LEASE_SECONDS)
        })
    }
}

/// What the keywords of an Email say about claims on it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Standing {
    Free,
    Claimed(Claim),
    /// Markers that are not exactly one readable claim. Nobody's to change.
    Conflicting,
}

/// The Email of a schedule, as one read at `state` showed it.
pub(super) struct Scheduled {
    pub(super) id: EmailId,
    pub(super) state: ObjectState<Email>,
    /// The submission carrying the message, as the Email states it. Not known
    /// under a claim.
    pub(super) carrier: Carrier,
    /// The verified hold, for a held Email.
    pub(super) hold: Option<Hold>,
    /// Whether it has the hold keyword, verified or not.
    pub(super) carries_hold: bool,
    standing: Standing,
    /// Every keyword stating the hold's digest or a claim.
    marks: Vec<Keyword>,
    /// The keywords of the staged send this Email went out for.
    pub(super) links: Vec<Keyword>,
    pub(super) draft: bool,
    /// `None` when the read did not say.
    mailboxes: Option<Vec<MailboxId>>,
}

impl Scheduled {
    /// Read from an Email with [`super::held_send::hold_properties`].
    pub(super) fn of(email: &Email, id: &EmailId, state: ObjectState<Email>) -> Self {
        let markers = super::held_send::operation_markers(email);
        let hold = super::held_send::verified(email);
        let claims: Vec<_> = markers
            .iter()
            .filter_map(|marker| Claim::parse(marker.as_str()))
            .collect();
        // A held Email has the claim alone, any other one the fixed keyword
        // beside it. One claimed before the late patch of its submission made
        // it a hold (`held_send::hold_stored`) has both, and is still that
        // worker's.
        let fixed = usize::from(markers.contains(&rescheduling_keyword()));
        let standing = match &claims[..] {
            [] if markers.is_empty() => Standing::Free,
            [claim] if markers.len() == 1 + fixed && (fixed == 1 || hold.is_some()) => {
                Standing::Claimed(claim.clone())
            }
            _ => Standing::Conflicting,
        };
        let mut marks = markers;
        marks.extend(super::held_send::digest_keywords(email));
        let carries_hold = super::held_send::carries_hold(email);
        let links = super::staged_send::link_keywords(email);
        let carrier = match &hold {
            Some(hold) => hold.carrier.clone(),
            None if carries_hold => super::held_send::stated_carrier(email),
            None => super::staged_send::filed_carrier(&links),
        };
        Self {
            id: id.clone(),
            state,
            carrier,
            hold,
            carries_hold,
            standing,
            marks,
            links,
            draft: email.keywords().contains(&DRAFT_KEYWORD),
            mailboxes: email
                .has_mailbox_ids()
                .then(|| email.mailbox_ids().into_iter().cloned().collect()),
        }
    }

    /// Whether the read said where the Email is.
    pub(super) fn has_mailboxes(&self) -> bool {
        self.mailboxes
            .as_ref()
            .is_some_and(|found| !found.is_empty())
    }

    pub(super) fn is_in(&self, mailbox: &MailboxId) -> bool {
        self.mailboxes
            .as_ref()
            .is_some_and(|mailboxes| mailboxes.contains(mailbox))
    }

    /// Whether `mailbox` is provably the only one holding the Email.
    pub(super) fn only_in(&self, mailbox: &MailboxId) -> bool {
        matches!(self.mailboxes.as_deref(), Some([only]) if only == mailbox)
    }

    /// Whether nothing claims the Email.
    pub(super) fn is_free(&self) -> bool {
        self.standing == Standing::Free
    }

    /// Whether the cancel door may claim this Email to cancel `target`, which
    /// a later read showed pending. An unclaimed Email it could never return
    /// to Drafts (already a draft, an unverifiable hold, unreadable
    /// mailboxes) is not claimed.
    pub(super) fn cancellable(&self, target: &EmailSubmissionId) -> bool {
        match &self.standing {
            Standing::Free => {
                self.hold.is_some()
                    || (self.mailboxes.is_some() && !self.draft && !self.carries_hold)
            }
            Standing::Claimed(claim) => match claim.phase {
                Phase::Withdrawing | Phase::Cancelling => claim.names(target),
                Phase::Withdrawn | Phase::Dispatching => true,
            },
            Standing::Conflicting => false,
        }
    }

    /// Whether a reschedule may claim this Email to move `target`, which a
    /// later read showed pending. A claim whose worker may still be running
    /// refuses: the user's other change comes first.
    pub(super) fn reschedulable(&self, target: &EmailSubmissionId) -> bool {
        match &self.standing {
            Standing::Free => true,
            Standing::Claimed(claim) => match claim.phase {
                Phase::Withdrawing | Phase::Cancelling => claim.names(target) && claim.expired(),
                Phase::Withdrawn => claim.expired(),
                Phase::Dispatching => true,
            },
            Standing::Conflicting => false,
        }
    }

    /// Patch the Email's claim to `mark`, or to none.
    fn mark(&self, patch: &mut EmailPatch, mark: Mark<'_>) {
        let wanted = match (&self.hold, mark) {
            (Some(hold), Mark::Claim(claim)) => vec![claim.keyword(Some(&hold.digest))],
            (Some(hold), Mark::Carrier(carrier)) => {
                vec![super::held_send::digest_keyword(&hold.digest, carrier)]
            }
            (None, mark) => {
                let mut wanted = self.unnamed_digests();
                match mark {
                    Mark::Claim(claim) => {
                        wanted.extend([rescheduling_keyword(), claim.keyword(None)]);
                        // The marker is only ever added in place of a claim.
                        if self.carrier != Carrier::Unknown {
                            self.mark_filed(patch, &Carrier::Accepted);
                        }
                    }
                    Mark::Carrier(carrier) => self.mark_filed(patch, carrier),
                }
                wanted
            }
        };
        self.replace_marks(patch, &wanted);
    }

    /// An unverifiable hold keeps its digest, but not its carrier, which the
    /// change of claims may outdate.
    fn unnamed_digests(&self) -> Vec<Keyword> {
        self.marks
            .iter()
            .filter(|mark| super::held_send::is_digest(mark))
            .map(super::held_send::unnamed)
            .collect()
    }

    /// State `carrier` in the accepted marker of a filed staging Email.
    fn mark_filed(&self, patch: &mut EmailPatch, carrier: &Carrier) {
        if !self.carries_hold
            && let Some(marker) = super::staged_send::restated_marker(&self.links, carrier)
        {
            self.put_marker(patch, &marker);
        }
    }

    /// Put the accepted marker `marker` in place of the one the Email has, or
    /// of the placeholder its import left for it.
    pub(super) fn put_marker(&self, patch: &mut EmailPatch, marker: &Keyword) {
        for link in &self.links {
            if link != marker && super::staged_send::is_acceptance(link) {
                patch.keyword(link, false);
            }
        }
        if !self.links.contains(marker) {
            patch.keyword(marker, true);
        }
    }

    /// End any claim and the relation to the draft the Email was sent in place
    /// of, on proof that the send was withdrawn. The Email is the user's from
    /// then on, where it is, and the draft may be sent again. While the
    /// relation stood, the server dropping the canceled submission would turn
    /// the withdrawn send into an accepted one.
    pub(super) fn detach(&self, patch: &mut EmailPatch) {
        self.replace_marks(patch, &self.unnamed_digests());
        for link in &self.links {
            patch.keyword(link, false);
        }
    }

    fn replace_marks(&self, patch: &mut EmailPatch, wanted: &[Keyword]) {
        for mark in &self.marks {
            if !wanted.contains(mark) {
                patch.keyword(mark, false);
            }
        }
        for mark in wanted {
            if !self.marks.contains(mark) {
                patch.keyword(mark, true);
            }
        }
    }

    /// Patch the Email into an ordinary draft: `$draft` on, and every keyword
    /// of the schedule and of the staged send it went out for off.
    fn unschedule(&self, patch: &mut EmailPatch) {
        patch.keyword(&keyword(DRAFT_KEYWORD), true);
        self.forget(patch);
    }

    /// Patch off every keyword of the schedule and of the staged send.
    pub(super) fn forget(&self, patch: &mut EmailPatch) {
        if self.carries_hold {
            patch.keyword(&keyword(super::held_send::HOLD_KEYWORD), false);
        }
        for mark in self.marks.iter().chain(&self.links) {
            patch.keyword(mark, false);
        }
    }

    /// Write one patch of this Email under the state it was read at.
    pub(super) async fn write(
        &self,
        mail: &MailAccount,
        edit: impl FnOnce(&mut EmailPatch),
    ) -> Result<(), crate::Error> {
        execute(mail, Guard::Exact(&self.state), || {
            let mut set = EmailSet::new();
            edit(set.update(self.id.clone()));
            Ok(set)
        })
        .await?
        .updated(&self.id)
        .map(drop)
    }

    /// End any claim, leaving an Email whose message `carrier` carries.
    pub(super) async fn release(
        &self,
        mail: &MailAccount,
        carrier: &Carrier,
    ) -> Result<(), crate::Error> {
        self.write(mail, |patch| self.mark(patch, Mark::Carrier(carrier)))
            .await
    }

    /// Hold the Email under its own id, whatever it carries now.
    pub(super) async fn hold(
        &self,
        mail: &MailAccount,
        drafts: &MailboxId,
        carrier: &Carrier,
    ) -> Result<(), crate::Error> {
        self.write(mail, |patch| {
            for mark in &self.marks {
                patch.keyword(mark, false);
            }
            super::held_send::hold_stored(patch, &self.id, drafts, carrier);
        })
        .await
    }
}

/// What a write leaves an Email marked as.
enum Mark<'a> {
    Claim(&'a Claim),
    /// No claim, and for a hold or a staging Email the submission carrying
    /// its message.
    Carrier(&'a Carrier),
}

/// Read a schedule's Email. `None`: it is gone.
pub(super) async fn read(
    mail: &MailAccount,
    id: &EmailId,
) -> Result<Option<Scheduled>, crate::Error> {
    let response = mail
        .call(
            EmailGet::new()
                .ids([id.clone()])
                .properties(super::held_send::hold_properties()),
        )
        .await?;
    let state = response.state().clone();
    if state.as_str().is_empty() {
        return Err(crate::Error::MissingResponseField("Email/get.state"));
    }
    let email = match response.answer(id, |email| email.id() == Some(id)) {
        crate::core::answer::IdAnswer::NotFound(_) => return Ok(None),
        answer => answer.into_result(id.as_str(), response.answer_context)?,
    };
    if !email.has_keywords() {
        return Err(crate::Error::MissingResponseField("Email/get.keywords"));
    }
    Ok(Some(Scheduled::of(email, id, state)))
}

/// The EmailSubmission state at which `submission` reads pending and names
/// `email`. `None` when it does not. A claim is installed only after this,
/// made after the read the claim is installed under (module doc).
pub(super) async fn pending_state(
    owner: &SubmissionAccount,
    submission: &EmailSubmissionId,
    email: &EmailId,
) -> Result<Option<ObjectState<EmailSubmission>>, crate::Error> {
    let rows = owner
        .call(EmailSubmissionGet::new().ids([submission.clone()]))
        .await?;
    let state = rows.state().clone();
    match rows.answer(submission, |row| row.id() == Some(submission)) {
        crate::core::answer::IdAnswer::NotFound(_) => Ok(None),
        answer => {
            let row = answer.into_result(submission.as_str(), rows.answer_context)?;
            Ok((matches!(row.undo_status(), Some(UndoStatus::Pending))
                && row.email_id() == Some(email))
            .then_some(state))
        }
    }
}

/// What entitles a caller to settle a claim: the generations it installed or
/// took, and whether an Email with no claim on it is its to restore too.
#[derive(Debug, Default)]
pub(super) struct Authority {
    generations: Vec<String>,
    /// Whether nobody else can still cancel the submission the claim names,
    /// so that a claim whose own cancel was refused may be released.
    sole: bool,
    /// The caller canceled the submission without a claim, and no other door
    /// can have acted on the message since.
    pub(super) unclaimed: bool,
    /// The carrier the Email stated before the caller's claim.
    replaced: Carrier,
}

impl Authority {
    fn over(claim: &Claim) -> Self {
        Self {
            generations: vec![claim.generation.clone()],
            ..Self::default()
        }
    }

    /// Extend it to the claim the Email already has, for a caller whose own
    /// claim was refused and who then cancels the submission that settles
    /// this one ([`Scheduled::cancellable`]).
    pub(super) fn and_existing(mut self, seen: &Scheduled) -> Self {
        if let Standing::Claimed(claim) = &seen.standing {
            self.generations.push(claim.generation.clone());
        }
        self.sole = false;
        self
    }

    /// Whether `seen` shows a claim of the caller's.
    pub(super) fn holds(&self, seen: &Scheduled) -> bool {
        self.owned(seen).is_some()
    }

    fn owned<'a>(&self, seen: &'a Scheduled) -> Option<&'a Claim> {
        match &seen.standing {
            Standing::Claimed(claim) if self.generations.contains(&claim.generation) => Some(claim),
            _ => None,
        }
    }
}

/// The errors a recovery step turned into a mere outcome, such as
/// [`DraftRestoration::Unconfirmed`]. The user needs no more than that, but
/// the sweep has to stop at them, and to know when the server asked to wait.
/// A step that lost a throttle sends nothing more for its Email.
#[derive(Debug, Default)]
pub(super) struct Lost(Option<bifrost_types::AccountError>);

impl Lost {
    pub(super) fn note(&mut self, error: crate::Error) {
        self.keep(sweep_error(error));
    }

    /// Keep `error`, unless one that reaches further is kept already.
    pub(super) fn keep(&mut self, error: bifrost_types::AccountError) {
        if self.0.as_ref().map(Reach::of) <= Some(Reach::of(&error)) {
            self.0 = Some(error);
        }
    }

    pub(super) fn throttled(&self) -> bool {
        self.0.as_ref().map(Reach::of) == Some(Reach::Pass)
    }
}

/// What a failed recovery says about the Emails after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reach {
    /// Nothing: a refusal or an unusable answer about this one.
    Email,
    /// The server does not answer now.
    Walk,
    /// The server asked to wait.
    Pass,
}

/// Whether the server wants no more requests for now.
pub(super) fn asks_to_wait(error: &bifrost_types::AccountError) -> bool {
    Reach::of(error) == Reach::Pass
}

impl Reach {
    fn of(error: &bifrost_types::AccountError) -> Self {
        use bifrost_types::AccountErrorKind as Kind;
        if !error.throttle_holds().is_empty() {
            return Self::Pass;
        }
        match error.kind() {
            Kind::Transport(_)
            | Kind::Authentication(_)
            | Kind::Server(_)
            | Kind::AccountClosed => Self::Walk,
            _ => Self::Email,
        }
    }
}

fn sweep_error(error: crate::Error) -> bifrost_types::AccountError {
    crate::sync::error::into_account_error(
        error,
        crate::sync::error::JmapErrorContext::new(AccountOperation::ScheduledSendsList),
    )
}

/// How installing a claim ended.
pub(super) enum Installed {
    Claimed(Authority),
    /// The Email changed since the read. Nothing was written.
    Moved,
    /// Refused, or unanswered with no sign of it since. The authority is over
    /// the claim an unanswered write may still leave.
    Refused(Box<bifrost_types::AccountError>, Authority),
}

/// Claim an Email to cancel `original`, under the exact state of the read
/// `seen`. A lost answer is decided by reading back.
pub(super) async fn install(
    mail: &MailAccount,
    seen: &Scheduled,
    phase: Phase,
    original: &EmailSubmissionId,
    operation: AccountOperation,
) -> Result<Installed, bifrost_types::AccountError> {
    let claim = Claim::mint(phase, Some(original), operation)?;
    let mut authority = Authority::over(&claim);
    authority.replaced = seen.carrier.clone();
    authority.sole = !matches!(
        &seen.standing,
        Standing::Claimed(replaced)
            if matches!(replaced.phase, Phase::Withdrawing | Phase::Cancelling)
    );
    Ok(put(mail, seen, &claim, authority, operation).await)
}

async fn put(
    mail: &MailAccount,
    seen: &Scheduled,
    claim: &Claim,
    authority: Authority,
    operation: AccountOperation,
) -> Installed {
    let convert = super::to_acct_err(operation);
    match seen
        .write(mail, |patch| seen.mark(patch, Mark::Claim(claim)))
        .await
    {
        Ok(()) => Installed::Claimed(authority),
        Err(error) if is_state_mismatch(&error) => Installed::Moved,
        Err(error @ crate::Error::Set(_)) => {
            Installed::Refused(Box::new(convert(error)), authority)
        }
        Err(error) => {
            let error = convert(error);
            // Not even a read while the server asks to wait. The authority
            // covers a claim that landed all the same.
            if asks_to_wait(&error) {
                return Installed::Refused(Box::new(error), authority);
            }
            match read(mail, &seen.id).await {
                Ok(Some(now)) if authority.owned(&now).is_some() => Installed::Claimed(authority),
                Ok(_) => Installed::Refused(Box::new(error), authority),
                Err(second) => {
                    let second = convert(second);
                    let told = if asks_to_wait(&second) { second } else { error };
                    Installed::Refused(Box::new(told), authority)
                }
            }
        }
    }
}

/// Finish the withdrawal of `submission` by a cancel that claimed nothing, or
/// lost sight of its claim. The caller proved that its own update turned the
/// submission from pending to canceled.
///
/// The Email is claimed as withdrawn first, like any other: the claim is what
/// keeps the draft behind a restamped Email from being sent meanwhile. Only
/// one nobody claims is taken, and a hold only if that submission can have
/// carried it. Where the claim is refused, the Email is returned without one
/// if no draft is behind it.
///
/// Until the claim, nothing keeps a draft left beside a restamped Email from
/// being sent again, and a declined send leaves no trace on any Email once it
/// is done. So such an Email is returned only when no such send can be done
/// or running: the EmailSubmission state is still `withdrawn_at`, the one the
/// cancel produced, and neither the draft nor another staging Email of it
/// exists (`staged_send::sole_copy`). Where the draft survives, the user has
/// the message there.
pub(super) async fn finish_unclaimed(
    owner: &SubmissionAccount,
    mail: &MailAccount,
    id: &EmailId,
    submission: &EmailSubmissionId,
    withdrawn_at: Option<&ObjectState<EmailSubmission>>,
    mut authority: Authority,
    operation: AccountOperation,
) -> DraftRestoration {
    use super::staged_send::{Source, source_of};
    for _ in 0..ATTEMPTS {
        let seen = match read(mail, id).await {
            Ok(Some(seen)) => seen,
            Ok(None) => return DraftRestoration::Gone,
            Err(_) => return DraftRestoration::Unconfirmed,
        };
        if authority.holds(&seen) {
            return finish(owner, mail, id, &authority, operation).await;
        }
        if !seen.is_free()
            || (seen.hold.as_ref()).is_some_and(|hold| !hold.carrier.admits(submission))
        {
            return DraftRestoration::Unconfirmed;
        }
        if !seen.cancellable(submission) {
            return DraftRestoration::NotAttempted;
        }
        match email_submitted(owner, id).await {
            Ok(false) => {}
            Ok(true) => return DraftRestoration::NotAttempted,
            Err(_) => return DraftRestoration::Unconfirmed,
        }
        if source_of(mail, &seen.links, id) != Source::Itself {
            let none = Vec::<EmailSubmissionId>::new();
            let unchanged = match owner.call(EmailSubmissionGet::new().ids(none)).await {
                Ok(now) => withdrawn_at == Some(now.state()) && !now.state().as_str().is_empty(),
                Err(_) => false,
            };
            let sole = super::staged_send::sole_copy(mail, &seen.links, id);
            if !unchanged || !matches!(sole.await, Ok(true)) {
                return DraftRestoration::Unconfirmed;
            }
        }
        match take_withdrawn(mail, &seen, operation).await {
            Some(Installed::Claimed(claimed)) => {
                return finish(owner, mail, id, &claimed, operation).await;
            }
            Some(Installed::Moved) => {}
            _ => {
                authority.unclaimed |= source_of(mail, &seen.links, id) == Source::Itself;
                return finish(owner, mail, id, &authority, operation).await;
            }
        }
    }
    DraftRestoration::Unconfirmed
}

/// Claim a free Email as withdrawn, on evidence read after `seen`.
async fn take_withdrawn(
    mail: &MailAccount,
    seen: &Scheduled,
    operation: AccountOperation,
) -> Option<Installed> {
    let claim = Claim::mint(Phase::Withdrawn, None, operation).ok()?;
    Some(put(mail, seen, &claim, Authority::over(&claim), operation).await)
}

/// A new dispatching generation, for one replacement attempt.
pub(super) fn next_dispatch() -> Result<Claim, bifrost_types::AccountError> {
    Claim::mint(Phase::Dispatching, None, AccountOperation::RescheduleSend)
}

/// Swap the worker's claim for the dispatching generation `next`, once per
/// replacement attempt and after that attempt's rival query (module doc).
/// `Ok(false)`: the claim is no longer the worker's, and nothing may be sent.
pub(super) async fn dispatch(
    mail: &MailAccount,
    id: &EmailId,
    authority: &mut Authority,
    next: &Claim,
) -> Result<bool, crate::Error> {
    for _ in 0..ATTEMPTS {
        let Some(seen) = read(mail, id).await? else {
            return Ok(false);
        };
        // Withdrawn under the worker: recovery is finishing the withdrawal.
        if !authority
            .owned(&seen)
            .is_some_and(|claim| matches!(claim.phase, Phase::Withdrawing | Phase::Dispatching))
        {
            return Ok(false);
        }
        authority.generations.push(next.generation.clone());
        match seen
            .write(mail, |patch| seen.mark(patch, Mark::Claim(next)))
            .await
        {
            Ok(()) => return Ok(true),
            Err(error) if is_state_mismatch(&error) => {}
            Err(error @ crate::Error::Set(_)) => return Err(error),
            Err(error) => {
                return match read(mail, id).await? {
                    Some(now)
                        if authority
                            .owned(&now)
                            .is_some_and(|claim| claim.generation == next.generation) =>
                    {
                        Ok(true)
                    }
                    _ => Err(error),
                };
            }
        }
    }
    Ok(false)
}

/// Release the claim of an acknowledged replacement, whose own pending row
/// protects the Email from here on. `carrier` is that replacement. Best
/// effort: a claim left behind is released by recovery, or taken by the next
/// cancel or reschedule.
pub(super) async fn release_dispatched(
    mail: &MailAccount,
    id: &EmailId,
    authority: &Authority,
    carrier: &Carrier,
) {
    for _ in 0..ATTEMPTS {
        let Ok(Some(seen)) = read(mail, id).await else {
            return;
        };
        if !authority
            .owned(&seen)
            .is_some_and(|claim| claim.phase == Phase::Dispatching)
        {
            return;
        }
        match seen.release(mail, carrier).await {
            Err(error) if is_state_mismatch(&error) => {}
            _ => return,
        }
    }
}

/// Release the caller's claim after its own cancel was proven not applied,
/// but only while the submission still reads pending or final. The Email names
/// it again if it did before. One it did not name is another client's, made
/// after bifrost's own went out or in its place, and then neither the cancel
/// of this one nor that of the one named before says that the message was
/// never sent. Proof that
/// this cancel failed is not proof that nobody withdrew the send: canceled by
/// another client, gone, or unreadable, the claim is left for recovery, and
/// so is one taken from a worker that may still cancel. Best effort.
pub(super) async fn release_unwithdrawn(
    owner: &SubmissionAccount,
    mail: &MailAccount,
    id: &EmailId,
    original: &EmailSubmissionId,
    authority: &Authority,
) {
    if !authority.sole {
        return;
    }
    for _ in 0..ATTEMPTS {
        let Ok(Some(seen)) = read(mail, id).await else {
            return;
        };
        if authority.owned(&seen).is_none() {
            return;
        }
        let Ok(rows) = owner
            .call(EmailSubmissionGet::new().ids([original.clone()]))
            .await
        else {
            return;
        };
        if !matches!(
            rows.answer(original, |row| row.id() == Some(original)),
            crate::core::answer::IdAnswer::Ok(row)
                if matches!(row.undo_status(), Some(UndoStatus::Pending | UndoStatus::Final))
        ) {
            return;
        }
        let carrier = if authority.replaced == Carrier::named(original) {
            &authority.replaced
        } else {
            &Carrier::Accepted
        };
        match seen.release(mail, carrier).await {
            Err(error) if is_state_mismatch(&error) => {}
            _ => return,
        }
    }
}

/// Finish a confirmed withdrawal: return the Email to Drafts as the one
/// editable draft of its message, or release the claim where another
/// submission or its placement says it must stay as it is. The caller knows
/// that the schedule was canceled and that no replacement of the generations
/// in `authority` can still land.
pub(super) async fn finish(
    owner: &SubmissionAccount,
    mail: &MailAccount,
    id: &EmailId,
    authority: &Authority,
    operation: AccountOperation,
) -> DraftRestoration {
    finish_noting(owner, mail, id, authority, operation, &mut Lost::default()).await
}

/// [`finish`], leaving in `lost` the error behind an outcome that has one.
async fn finish_noting(
    owner: &SubmissionAccount,
    mail: &MailAccount,
    id: &EmailId,
    authority: &Authority,
    operation: AccountOperation,
    lost: &mut Lost,
) -> DraftRestoration {
    use DraftRestoration::{Gone, NotAttempted, Refused, Restored, Unconfirmed};
    let mut roles = None;
    let mut unrecordable = false;
    for _ in 0..FINISH_READS {
        let seen = match read(mail, id).await {
            Ok(Some(seen)) => seen,
            Ok(None) => return Gone,
            Err(error) => {
                lost.note(error);
                return Unconfirmed;
            }
        };
        match authority.owned(&seen) {
            Some(claim) if claim.phase != Phase::Withdrawn && !unrecordable => {
                let withdrawn = claim.withdrawn();
                match seen
                    .write(mail, |patch| seen.mark(patch, Mark::Claim(&withdrawn)))
                    .await
                {
                    Ok(()) => {}
                    Err(error) if is_state_mismatch(&error) => {}
                    // The claim it has still protects the rest.
                    Err(error) => {
                        lost.note(error);
                        if lost.throttled() {
                            return Unconfirmed;
                        }
                        unrecordable = true;
                    }
                }
                continue;
            }
            Some(_) => {}
            None if authority.unclaimed && seen.is_free() => {}
            None => return Unconfirmed,
        }
        let live = match email_submitted(owner, id).await {
            Ok(live) => live,
            Err(error) => {
                lost.note(error);
                return Unconfirmed;
            }
        };
        let drafts = if live {
            None
        } else if let Some(hold) = &seen.hold {
            Some((hold.drafts.clone(), None))
        } else {
            if roles.is_none() {
                let wanted = [FolderRole::Sent, FolderRole::Drafts];
                match super::containers::role_mailboxes(mail, &wanted, operation).await {
                    Ok(found) => roles = Some(found),
                    Err(error) => {
                        lost.keep(error);
                        return Unconfirmed;
                    }
                }
            }
            let roles = roles.as_ref().expect("resolved above");
            let Some(mailboxes) = &seen.mailboxes else {
                return Unconfirmed;
            };
            match (roles.get(&FolderRole::Sent), roles.get(&FolderRole::Drafts)) {
                (Some(sent), Some(drafts))
                    if mailboxes.contains(sent) && !seen.draft && !seen.carries_hold =>
                {
                    Some((drafts.clone(), Some(sent.clone())))
                }
                // The submission's own patch did not move it to Sent.
                (_, Some(drafts))
                    if mailboxes.contains(drafts)
                        && !seen.draft
                        && !seen.carries_hold
                        && super::staged_send::names_draft(&seen.links) =>
                {
                    Some((drafts.clone(), None))
                }
                (Some(sent), None) if mailboxes.contains(sent) => return Unconfirmed,
                (None, _) => return Unconfirmed,
                _ => None,
            }
        };
        let Some((drafts, sent)) = drafts else {
            if seen.is_free() {
                return NotAttempted;
            }
            let ended = if live {
                seen.release(mail, &Carrier::Accepted).await
            } else {
                seen.write(mail, |patch| seen.detach(patch)).await
            };
            match ended {
                Ok(()) => return NotAttempted,
                Err(error) if is_state_mismatch(&error) => continue,
                Err(error) => {
                    let refused = matches!(error, crate::Error::Set(_));
                    lost.note(error);
                    return if refused { Refused } else { Unconfirmed };
                }
            }
        };
        match settle_source(mail, &seen.links, id, Some(&drafts), &seen.state, lost).await {
            Settled::Clear | Settled::Unproven => {}
            Settled::Moved if lost.throttled() => return Unconfirmed,
            Settled::Moved => continue,
            Settled::Stays => return Unconfirmed,
        }
        let restored = seen
            .write(mail, |patch| {
                seen.unschedule(patch);
                if let Some(sent) = &sent {
                    if sent != &drafts {
                        patch.mailbox_id(sent, false);
                    }
                    patch.mailbox_id(&drafts, true);
                }
            })
            .await;
        match restored {
            Ok(()) => return Restored,
            Err(error) if is_state_mismatch(&error) => {}
            Err(crate::Error::Set(error))
                if *error.error_type() == crate::core::set::SetErrorType::NotFound =>
            {
                return Gone;
            }
            Err(error) => {
                let refused = matches!(error, crate::Error::Set(_));
                lost.note(error);
                return if refused { Refused } else { Unconfirmed };
            }
        }
    }
    Unconfirmed
}

/// A bare import proves no submission. Its own request may yet destroy
/// it after a refusal. A claim that replaced the verified digest proves
/// acceptance because we installed it only after reading a pending row.
async fn accepted_hold(owner: &SubmissionAccount, seen: &Scheduled) -> Result<bool, crate::Error> {
    if !super::staged_send::names_draft(&seen.links) {
        return Ok(false);
    }
    let claimed = matches!((&seen.standing, &seen.hold),
        (Standing::Claimed(claim), Some(hold)) if claim.digest.as_ref() == Some(&hold.digest));
    if claimed
        || seen.carrier != Carrier::Unknown
        || super::staged_send::filed_carrier(&seen.links) != Carrier::Unknown
    {
        return Ok(true);
    }
    super::held_send::named_by(owner, &seen.id, UndoStatus::Canceled).await
}

/// A user giving up a withdrawal or taking back a hold expects another
/// device's outbox to stop too. Keep the link until the proven source is
/// retired. Even a lost destroy answer can mean success, so read again
/// before detaching if the state may have changed.
async fn ready_to_detach(
    mail: &MailAccount,
    seen: &Scheduled,
    drafts: &MailboxId,
    attempts_left: u32,
) -> Result<bool, bifrost_types::AccountError> {
    let mut lost = Lost::default();
    match settle_source(
        mail,
        &seen.links,
        &seen.id,
        Some(drafts),
        &seen.state,
        &mut lost,
    )
    .await
    {
        Settled::Clear | Settled::Unproven => Ok(true),
        Settled::Moved if attempts_left > 0 && !lost.throttled() => Ok(false),
        Settled::Moved | Settled::Stays => {
            let op = AccountOperation::RescheduleSend;
            Err(match lost.0 {
                Some(error) => error
                    .into_builder()
                    .operation(op)
                    .try_build()
                    .expect("source retirement error"),
                None => super::staged_send::unsettled(op),
            })
        }
    }
}

/// Give the user back a message whose send nobody can account for any more,
/// after they accepted that it may have gone out or still may. An Outlook
/// user needs to manage the message even when the provider purged the
/// outcome. Nothing here recalls a submission already in flight.
///
/// A filed Email only loses its claim and keeps its place; releasing a
/// withdrawal also gives up its return to Drafts. A held one would still be
/// held without its claim, and every door refuses it, so it becomes an
/// ordinary draft: claimed or not, with a hold that verifies or not. While a
/// pending or final submission names it, it is that send's, and loses at most
/// a claim. As on a cancel, retire a proven source before detaching a
/// message whose submission was accepted.
pub(in crate::sync) async fn abandon(
    owner: Option<&SubmissionAccount>,
    mail: &MailAccount,
    id: &EmailId,
) -> Result<AbandonedClaim, bifrost_types::AccountError> {
    const OP: AccountOperation = AccountOperation::RescheduleSend;
    let failed = |error| {
        crate::sync::error::into_account_error(error, crate::sync::error::JmapErrorContext::new(OP))
    };
    let mut attempts_left = ATTEMPTS;
    loop {
        attempts_left -= 1;
        let Some(seen) = read(mail, id).await.map_err(failed)? else {
            return Ok(AbandonedClaim::Nothing);
        };
        let written = if !seen.carries_hold {
            let Standing::Claimed(claim) = &seen.standing else {
                return Ok(AbandonedClaim::Nothing);
            };
            if claim.phase == Phase::Withdrawn {
                // Withdrawal proves acceptance even after the server
                // has purged the canceled submission.
                if super::staged_send::names_draft(&seen.links) {
                    let drafts = super::containers::role_mailboxes(mail, &[FolderRole::Drafts], OP)
                        .await?
                        .remove(&FolderRole::Drafts)
                        .ok_or_else(|| super::containers::missing_role_mailbox(OP))?;
                    if !ready_to_detach(mail, &seen, &drafts, attempts_left).await? {
                        continue;
                    }
                }
                seen.write(mail, |patch| seen.detach(patch)).await
            } else {
                seen.release(mail, &Carrier::Accepted).await
            }
            .map(|()| AbandonedClaim::Released)
        } else {
            let owner = owner.ok_or_else(|| {
                crate::sync::error::unsupported_error(
                    OP,
                    None,
                    bifrost_types::UnsupportedReason::SubmissionUnavailable,
                    "JMAP submission capability not available",
                )
            })?;
            match email_submitted(owner, id).await.map_err(failed)? {
                true if seen.is_free() => return Ok(AbandonedClaim::Nothing),
                true => seen
                    .release(mail, &Carrier::Accepted)
                    .await
                    .map(|()| AbandonedClaim::Released),
                false => {
                    // One moved out of the mailbox it was held in keeps its
                    // place and is a draft again as well.
                    let drafts = match &seen.hold {
                        Some(hold) => hold.drafts.clone(),
                        None => super::containers::role_mailboxes(mail, &[FolderRole::Drafts], OP)
                            .await?
                            .remove(&FolderRole::Drafts)
                            .ok_or_else(|| super::containers::missing_role_mailbox(OP))?,
                    };
                    if accepted_hold(owner, &seen).await.map_err(failed)?
                        && !ready_to_detach(mail, &seen, &drafts, attempts_left).await?
                    {
                        continue;
                    }
                    seen.write(mail, |patch| {
                        seen.unschedule(patch);
                        if !seen.is_in(&drafts) {
                            patch.mailbox_id(&drafts, true);
                        }
                    })
                    .await
                    .map(|()| AbandonedClaim::ReturnedToDrafts)
                }
            }
        };
        match written {
            Err(error) if attempts_left > 0 && is_state_mismatch(&error) => {}
            written => return written.map_err(failed),
        }
    }
}

/// The Emails one sweep walks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Kind {
    Held,
    Filed,
}

/// Where every walk of an account stands, by owner. Kept for as long as the
/// connection.
#[derive(Debug, Default)]
pub(in crate::sync) struct Walks {
    positions: HashMap<(String, Kind), u64>,
    /// The walk [`settle_sends`] last started, so that one cut short is
    /// followed by the others and not by itself.
    last: Option<(String, Kind)>,
}

impl Walks {
    pub(super) fn position(&mut self, owner: &SubmissionAccount, kind: Kind) -> &mut u64 {
        self.positions
            .entry((owner.id_str().to_owned(), kind))
            .or_default()
    }
}

/// Walk the schedule Emails of every owner (`Account::settle_sends`). A
/// server that asks to wait ends it. Any other failure ends only the walk it
/// hit, and the first one is returned, save that of an owner whose server
/// cannot list such Emails: `Unsupported` would speak for the whole account.
pub(in crate::sync) async fn settle_sends(
    owners: Vec<SubmissionAccount>,
    walks: Arc<Mutex<Walks>>,
) -> Result<(), bifrost_types::AccountError> {
    let mut walks = walks.lock().await;
    let mut units: Vec<_> = owners
        .iter()
        .flat_map(|owner| [Kind::Held, Kind::Filed].map(|kind| (owner, kind)))
        .collect();
    let key = |(owner, kind): &(&SubmissionAccount, Kind)| (owner.id_str().to_owned(), *kind);
    units.sort_unstable_by_key(key);
    let first = units
        .iter()
        .position(|unit| Some(key(unit)) > walks.last)
        .unwrap_or(0);
    units.rotate_left(first);
    let mut failed = None;
    for unit in units {
        walks.last = Some(key(&unit));
        let (owner, kind) = unit;
        if let Err(error) = sweep(owner, kind, walks.position(owner, kind), Extent::Walk).await {
            if asks_to_wait(&error) {
                return Err(error);
            }
            if !matches!(
                error.kind(),
                bifrost_types::AccountErrorKind::Unsupported(_)
            ) {
                failed.get_or_insert(error);
            }
        }
    }
    failed.map_or(Ok(()), Err)
}

/// How far one sweep goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Extent {
    Window,
    /// Every Email there is when it starts, so that mail arriving meanwhile
    /// cannot keep it going.
    Walk,
}

/// Recover schedule Emails and advance the owner's walk. A failure that says
/// something about the server ends it, and the Email it hit has its turn
/// again with the next round. The position is moved past each Email before the work on it starts,
/// so a caller that drops this future has not wasted what came before.
pub(super) async fn sweep(
    owner: &SubmissionAccount,
    kind: Kind,
    position: &mut u64,
    extent: Extent,
) -> Result<(), bifrost_types::AccountError> {
    // An owner that serves no mail holds no Email.
    let Ok(mail) = owner.view::<crate::core::capability::Mail>() else {
        return Ok(());
    };
    let mut left: Option<usize> = None;
    loop {
        let found = window(&mail, kind, *position).await.map_err(sweep_error)?;
        let all = match extent {
            Extent::Window => SWEEP_LIMIT,
            Extent::Walk => found.total().unwrap_or(SWEEP_LIMIT),
        };
        let budget = left.get_or_insert(all);
        if found.ids().is_empty() || found.position() != *position {
            // Past the end: the walk starts again.
            if std::mem::take(position) == 0 || extent == Extent::Window {
                return Ok(());
            }
            continue;
        }
        for id in found.into_ids() {
            if *budget == 0 {
                return Ok(());
            }
            *budget -= 1;
            *position = position.saturating_add(1);
            let mut lost = Lost::default();
            match recover(owner, &mail, &id, kind, &mut lost).await {
                // Removal shrinks the walk behind the position. With concurrent
                // mail changes a window may skip rows until the next round.
                Ok(true) => *position -= 1,
                Ok(false) => {}
                Err(error) => lost.note(error),
            }
            if let Some(error) = lost.0
                && Reach::of(&error) > Reach::Email
            {
                return Err(error);
            }
        }
        if *budget == 0 || extent == Extent::Window {
            return Ok(());
        }
    }
}

async fn window(
    mail: &MailAccount,
    kind: Kind,
    position: u64,
) -> Result<crate::core::query::QueryResponse<Email>, crate::Error> {
    // A position no server could have answered starts the walk again.
    let position = crate::core::query::QueryPosition::try_from(position)
        .unwrap_or_else(|_| crate::core::query::QueryPosition::from(0));
    let fixed = match kind {
        Kind::Held => keyword(super::held_send::HOLD_KEYWORD),
        Kind::Filed => rescheduling_keyword(),
    };
    mail.call(
        crate::email::EmailQuery::new()
            .filter(crate::email::query::Filter::has_keyword(fixed))
            .position(position)
            .limit(SWEEP_LIMIT)
            .calculate_total(true),
    )
    .await
}

/// Recover one Email. `Ok(true)` when it left the walk.
async fn recover(
    owner: &SubmissionAccount,
    mail: &MailAccount,
    id: &EmailId,
    kind: Kind,
    lost: &mut Lost,
) -> Result<bool, crate::Error> {
    let Some(seen) = read(mail, id).await? else {
        return Ok(false);
    };
    if seen.hold.is_some() != (kind == Kind::Held) {
        return Ok(false);
    }
    let claim = match &seen.standing {
        Standing::Free if kind == Kind::Held => {
            if super::held_send::settle_sent(owner, mail, id, lost).await? {
                return Ok(true);
            }
            if lost.throttled() {
                return Ok(false);
            }
            return recover_unclaimed(owner, mail, &seen, lost).await;
        }
        Standing::Claimed(claim) => claim,
        _ => return Ok(false),
    };
    // The submission a claim that was not a withdrawal leaves the message to.
    let carrier = match claim.phase {
        // Only bifrost 0.2 dated one, and its worker may still be running.
        Phase::Withdrawn if !claim.expired() => return Ok(false),
        Phase::Withdrawn => None,
        // Any submission settles its one create (module doc), and none is
        // proven to be it.
        Phase::Dispatching => {
            if !email_submitted(owner, id).await? {
                return Ok(false);
            }
            Some(Carrier::Accepted)
        }
        Phase::Withdrawing if !claim.expired() => return Ok(false),
        // The user cancelled or moved this very submission in this client, so
        // its cancel returns the message, whoever made it and whichever
        // carrier the Email stated. Another client may have moved the schedule
        // before, and then nothing was ever sent. A final one is never
        // canceled any more, so its name returns nothing.
        Phase::Withdrawing | Phase::Cancelling => {
            let hint = claim.hint.clone().unwrap_or_default();
            match listed_status(owner, id, &hint).await? {
                Listed::Row(Some(UndoStatus::Canceled)) => None,
                Listed::Row(Some(UndoStatus::Final)) => Some(Carrier::Named(hint)),
                _ => return Ok(false),
            }
        }
    };
    if let Some(carrier) = carrier {
        seen.release(mail, &carrier).await?;
        // A held Email whose send went out is removed by the next pass.
        return Ok(kind == Kind::Filed);
    }
    Ok(left_the_walk(
        finish_noting(
            owner,
            mail,
            id,
            &Authority::over(claim),
            AccountOperation::ScheduledSendsList,
            lost,
        )
        .await,
        kind,
    ))
}

fn left_the_walk(ended: DraftRestoration, kind: Kind) -> bool {
    match ended {
        DraftRestoration::Restored | DraftRestoration::Gone => true,
        DraftRestoration::NotAttempted => kind == Kind::Filed,
        _ => false,
    }
}

/// Finish the withdrawal of a hold nobody claims, once its own carrier is
/// canceled and nothing else can send it. The claim is installed under
/// `seen`, which is older than that evidence. A hold that names no carrier,
/// or one the server no longer lists, is left: it may have gone out.
async fn recover_unclaimed(
    owner: &SubmissionAccount,
    mail: &MailAccount,
    seen: &Scheduled,
    lost: &mut Lost,
) -> Result<bool, crate::Error> {
    const OP: AccountOperation = AccountOperation::ScheduledSendsList;
    let id = &seen.id;
    let (Some(_), Carrier::Named(hint)) = (&seen.hold, &seen.carrier) else {
        return Ok(false);
    };
    if email_submitted(owner, id).await?
        || listed_status(owner, id, hint).await? != Listed::Row(Some(UndoStatus::Canceled))
    {
        return Ok(false);
    }
    let authority = match take_withdrawn(mail, seen, OP).await {
        Some(Installed::Claimed(authority)) => authority,
        Some(Installed::Refused(error, _)) => {
            lost.keep(*error);
            return Ok(false);
        }
        Some(Installed::Moved) | None => return Ok(false),
    };
    Ok(left_the_walk(
        finish_noting(owner, mail, id, &authority, OP, lost).await,
        Kind::Held,
    ))
}

/// What the server says of one submission naming an Email.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Listed {
    /// It is listed, with this readable `undoStatus`.
    Row(Option<UndoStatus>),
    /// The complete list does not have it.
    Absent,
    /// The answers prove neither.
    Unclear,
}

/// Look up the submission naming `id` whose id hashes to `hint`, in the
/// complete list read under one `queryState`.
pub(super) async fn listed_status(
    owner: &SubmissionAccount,
    id: &EmailId,
    hint: &str,
) -> Result<Listed, crate::Error> {
    use crate::email_submission::query::Filter;
    let mut ids: Vec<EmailSubmissionId> = Vec::new();
    let mut pinned = None;
    for page in 0.. {
        let position = u64::try_from(ids.len()).unwrap_or(u64::MAX);
        let Ok(position) = crate::core::query::QueryPosition::try_from(position) else {
            return Ok(Listed::Unclear);
        };
        let found = owner
            .call(
                crate::email_submission::EmailSubmissionQuery::new()
                    .filter(Filter::email_ids([id.clone()]))
                    .position(position)
                    .calculate_total(true),
            )
            .await?;
        let state = found.query_state().to_string();
        let Some(total) = found.total() else {
            return Ok(Listed::Unclear);
        };
        if *pinned.get_or_insert_with(|| state.clone()) != state
            || usize::try_from(found.position()) != Ok(ids.len())
        {
            return Ok(Listed::Unclear);
        }
        let more = found.into_ids();
        let empty = more.is_empty();
        ids.extend(more);
        if ids.len() == total {
            break;
        }
        if empty || page == ORIGINAL_LOOKUP_PAGES {
            return Ok(Listed::Unclear);
        }
    }
    let matching: Vec<_> = ids
        .iter()
        .filter(|candidate| submission_hint(candidate) == hint)
        .collect();
    let original = match matching.as_slice() {
        [original] => original,
        [] => return Ok(Listed::Absent),
        _ => return Ok(Listed::Unclear),
    };
    let original = (*original).clone();
    let rows = owner
        .call(EmailSubmissionGet::new().ids([original.clone()]))
        .await?;
    match rows.answer(&original, |row| row.id() == Some(&original)) {
        crate::core::answer::IdAnswer::Ok(row) if row.email_id() == Some(id) => {
            Ok(Listed::Row(row.undo_status().copied()))
        }
        _ => Ok(Listed::Unclear),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claim_reads_back_from_its_keyword_with_and_without_a_digest() {
        let original = EmailSubmissionId::new("Sub-Case-1");
        let digest = "ab".repeat(32);
        for (phase, named) in [
            (Phase::Withdrawing, Some(&original)),
            (Phase::Cancelling, Some(&original)),
            (Phase::Withdrawn, None),
            (Phase::Dispatching, None),
        ] {
            let claim = Claim::mint(phase, named, AccountOperation::RescheduleSend).unwrap();
            for digest in [None, Some(digest.as_str())] {
                let text = claim.keyword(digest);
                assert!(text.as_str().len() <= 255);
                assert_eq!(text.as_str(), text.as_str().to_ascii_lowercase());
                assert!(bifrost_types::compose::draft_markers::is_operation_marker(
                    text.as_str()
                ));
                let read = Claim::parse(text.as_str()).expect("a claim");
                assert_eq!(read.digest.as_deref(), digest);
                assert_eq!(
                    Claim {
                        digest: None,
                        ..read
                    },
                    claim
                );
            }
            assert_eq!(claim.names(&original), named.is_some());
            // Ids are case-sensitive: another id does not match.
            assert!(!claim.names(&EmailSubmissionId::new("sub-case-1")));
        }
    }

    #[test]
    fn only_a_whole_claim_is_read() {
        let old = Claim::parse("$bifrost-withdrawn-0000000000000001-1").expect("the 0.2 form");
        assert!(old.expired());
        assert!(
            !Claim::parse(&format!("$bifrost-withdrawn-0000000000000001-{}", u64::MAX))
                .unwrap()
                .expired()
        );
        for text in [
            "$bifrost-withdrawn-conflict",
            "$bifrost-dispatching-conflict",
            "$bifrost-dispatching-0000000000000001-1",
            "$bifrost-withdrawing-0000000000000001-1",
            "$bifrost-withdrawing-0000000000000001-00000000000000",
            "$bifrost-rescheduling",
            "$bifrost-held",
        ] {
            assert_eq!(Claim::parse(text), None, "{text}");
        }
    }
}
