//! The held Email of a send that declined its Sent copy.
//!
//! RFC 8621 s7.5 runs `onSuccessDestroyEmail` when the submission is
//! created, not when the message leaves. A schedule would then have nothing
//! left to resubmit, and a send the server is still handing off, which it may
//! list as pending and let the user cancel, nothing to give back. An Outlook
//! user expects to move a scheduled send, and to find a message they stopped
//! in the Outbox, whether or not they keep a Sent copy. So the Email of a
//! declined send is HELD: in Drafts, without `$draft` (no door offers it for
//! editing or sending), carrying two bifrost keywords, until its submission
//! is final. `declined` removes it at once when it already is.
//!
//! The keywords: [`HOLD_KEYWORD`], fixed, so a sweep can find held Emails
//! (`hasKeyword` matches one exact keyword); and a digest keyword binding the
//! hold to something immutable of the Email and to the Drafts mailbox it is
//! held in: its Message-ID ([`created_digest`]), the blob it was imported
//! from ([`imported_digest`]) or its id ([`stored_digest`]). Only an Email
//! that reproduces its digest with one of its mailboxes can be restored or
//! swept. A marker copied by another client onto another message or outside
//! that mailbox cannot authorize either operation; a same-message copy can
//! (see [`created_digest`]).
//!
//! The digest keyword also names the [`Carrier`]: the last submission that
//! can carry the message. A cancel in another client leaves an unclaimed hold
//! beside a canceled submission, and so do a reschedule whose replacement
//! went out and was purged by the server, and another client that submitted a
//! message bifrost had sent and canceled only that. Restoring the last two
//! would offer a sent message as unsent. The carrier tells them apart: only a
//! hold whose own carrier was canceled is restored. It is positive evidence,
//! so a hold without a name is never restored on its own.
//!
//! No hold is created with a carrier: the submission has no id yet. The send
//! door adds it once its create answered (`declined`). Only an operation that
//! was told the id writes one. A submission found by a query is not proven to
//! be the one that carries the message, however alone it is and whenever it
//! is due: the server may have dropped the right one, and any client can
//! submit the Email again. So a send whose answer was lost, once canceled in
//! another client, waits for the user (`schedule_claim::abandon`).
//!
//! A stored draft is submitted as it stands, and the submission's
//! `onSuccessUpdateEmail` turns it into a hold ([`hold_stored`]). An earlier,
//! canceled submission may name the same Email. That patch is not part of the
//! submission: refused, it leaves an ordinary draft behind a live send. A
//! restamped draft (`staged_send`) goes out as a staging Email imported held,
//! naming the draft it replaced. Whoever restores or removes that payload
//! first retires the draft, on evidence that the payload was submitted, so a
//! cancelled send never leaves two drafts of one message.
//!
//! A held Email may also be filed in other mailboxes. An Outlook user never
//! expects to lose a message they filed, so the sweep destroys only a hold
//! Drafts alone contains, and takes any other one out of Drafts.
//!
//! A cancel or a reschedule works on a held Email under a claim, which takes
//! the place of the digest keyword and carries the digest; `schedule_claim`
//! has the protocol, for held and filed Emails alike. The queue sweep settles
//! abandoned claims and canceled carriers there and removes, here, an
//! unclaimed hold once a final submission and no pending one names it
//! ([`settle_sent`]). Which of the two a submission is comes from its row,
//! never from a query ([`standing`]).
//!
//! What protects the hold from other doors: the `$bifrost-` keyword
//! namespace is reserved (`mail_set::is_reserved_keyword`), so no caller
//! flag write can add or remove a hold marker and the public flag views
//! never show one; and every draft door refuses an Email carrying
//! [`HOLD_KEYWORD`] (`draft_update::check_editable`). Generic writes that
//! replace keywords, add `$draft`, change membership or destroy correlate an Email/get
//! and refuse the hold marker, including during reschedule. The exact read
//! state guards every admitted write. Whole-keyword replacement preserves
//! other reserved markers. A claim on any schedule's Email is refused by the
//! same doors.

use super::retire::Retired;
use super::schedule_claim::{Claim, Lost, Scheduled, submission_hint};
use super::staged_send::{Settled, settle_source};
use super::{MailAccount, SubmissionAccount};
use crate::core::id::BlobId;
use crate::email::keyword::Keyword;
use crate::email::{DRAFT_KEYWORD, Email, EmailId, EmailPatch, EmailSet, Property};
use crate::email_submission::{EmailSubmissionGet, EmailSubmissionId, UndoStatus};
use crate::mailbox::MailboxId;
use crate::sync::error::is_state_mismatch;
use crate::sync::mail_set::{Guard, execute};

pub(super) use bifrost_types::compose::draft_markers::HOLD_KEYWORD;
use bifrost_types::compose::draft_markers::is_operation_marker;
use std::collections::HashSet;

/// The prefix of the digest keyword binding a hold to its Email.
const DIGEST_PREFIX: &str = "$bifrost-hold-";

/// Reads one settlement of a sent hold makes before leaving it for later.
const ATTEMPTS: u32 = 4;

/// The digest of a hold: lowercase hex SHA-256 of the Message-ID (as written,
/// case kept), a NUL, and the native id of the holding mailbox. Lowercase
/// because RFC 8621 keywords are case-insensitive and servers return them
/// lowercased.
///
/// It is a consistency check, not authentication: it detects a held Email
/// whose Message-ID or mailbox changed, and anyone can recompute it. It is
/// deliberately NOT bound to the Email's native id. That id is assigned by
/// the server at create, so binding it needs a write after the create;
/// done after the submission it opens a held-but-unverifiable window, done
/// before it splits today's single create-and-submit request into a staged
/// phase with a recovery rule of its own. Both were rejected for this
/// limit: a copy of a held Email kept in the same Drafts mailbox with the
/// same Message-ID and the private markers, which another client then
/// submits and leaves there, satisfies the sweep (a final submission names
/// it, none pending) and is destroyed by bifrost. Restore is not exposed:
/// its id always comes from the withdrawn submission. Revisit if a client
/// that copies `$bifrost-` keywords turns up.
fn created_digest(message_id: &str, mailbox: &MailboxId) -> String {
    digest_of(&[message_id, mailbox.as_str()])
}

/// The digest of an Email that existed before it was held: over its native
/// id, which no copy shares. The third part keeps the two digests apart.
fn stored_digest(id: &EmailId, mailbox: &MailboxId) -> String {
    digest_of(&["email", id.as_str(), mailbox.as_str()])
}

/// The digest of an Email imported held: over the blob it was imported from,
/// which RFC 8621 makes an immutable property, so a message whose bytes name
/// no Message-ID can be held. A server that repairs the import answers
/// another blob, and the hold does not verify until `declined` binds the id.
fn imported_digest(blob: &BlobId, mailbox: &MailboxId) -> String {
    digest_of(&["blob", blob.as_str(), mailbox.as_str()])
}

fn digest_of(parts: &[&str]) -> String {
    use sha2::Digest;
    use std::fmt::Write;
    let mut hasher = sha2::Sha256::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            hasher.update([0]);
        }
        hasher.update(part.as_bytes());
    }
    let mut digest = String::with_capacity(64);
    for byte in hasher.finalize() {
        let _ = write!(digest, "{byte:02x}");
    }
    digest
}

/// Which submission carries the message of a hold nothing claims. If it was
/// canceled, no bifrost door sent the message since.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum Carrier {
    /// The one whose id hashes to this [`submission_hint`].
    Named(String),
    /// A submission of the Email was accepted, and which one carries the
    /// message is not known. Whatever ends a claim without a name writes
    /// this: a claim is only installed on an Email a pending submission names.
    /// It keeps the draft behind a payload from being sent again, and never
    /// restores anything.
    Accepted,
    /// Nothing says that a submission was accepted.
    #[default]
    Unknown,
}

const ACCEPTED_CARRIER: &str = "accepted";

impl Carrier {
    pub(super) fn named(submission: &EmailSubmissionId) -> Self {
        Self::Named(submission_hint(submission))
    }

    /// Whether the hold can be that of `submission`.
    pub(super) fn admits(&self, submission: &EmailSubmissionId) -> bool {
        !matches!(self, Self::Named(_)) || *self == Self::named(submission)
    }
}

/// The keyword a hold's digest is stored as while nothing claims the Email.
pub(super) fn digest_keyword(digest: &str, carrier: &Carrier) -> Keyword {
    let mut text = format!("{DIGEST_PREFIX}{digest}");
    match carrier {
        Carrier::Named(hint) => text.push_str(&format!("-{hint}")),
        Carrier::Accepted => text.push_str(&format!("-{ACCEPTED_CARRIER}")),
        Carrier::Unknown => {}
    }
    Keyword::parse(text).expect("a prefix, lowercase hex and a carrier form a valid keyword")
}

/// The digest and the carrier a digest keyword states.
fn parse_digest(keyword: &str) -> Option<(&str, Carrier)> {
    let text = keyword.strip_prefix(DIGEST_PREFIX)?;
    let hex =
        |text: &str, len| text.len() == len && text.bytes().all(|byte| byte.is_ascii_hexdigit());
    let (digest, carrier) = match text.split_once('-') {
        None => (text, Carrier::Unknown),
        Some((digest, ACCEPTED_CARRIER)) => (digest, Carrier::Accepted),
        Some((digest, hint)) if hex(hint, 16) => (digest, Carrier::Named(hint.to_owned())),
        // The digest holds whatever is stated beside it.
        Some((digest, _)) => (digest, Carrier::Unknown),
    };
    hex(digest, 64).then_some((digest, carrier))
}

/// `mark` after a claim: with no name, and saying that a submission was
/// accepted. A hold that does not verify where the Email is now may verify
/// again after a move, and must not name a submission that was replaced
/// meanwhile.
pub(super) fn unnamed(mark: &Keyword) -> Keyword {
    match parse_digest(mark.as_str()) {
        Some((digest, _)) => digest_keyword(digest, &Carrier::Accepted),
        None => mark.clone(),
    }
}

/// The carrier an Email's one digest keyword states, whether or not the
/// digest verifies where the Email is now.
pub(super) fn stated_carrier(email: &Email) -> Carrier {
    match &digest_keywords(email)[..] {
        [mark] => parse_digest(mark.as_str()).map(|(_, carrier)| carrier),
        _ => None,
    }
    .unwrap_or_default()
}

pub(super) fn is_digest(keyword: &Keyword) -> bool {
    keyword.as_str().starts_with(DIGEST_PREFIX)
}

pub(super) fn digest_keywords(email: &Email) -> Vec<Keyword> {
    email
        .keywords()
        .into_iter()
        .map(|keyword| Keyword::parse(keyword).expect("decoded Email keyword"))
        .filter(is_digest)
        .collect()
}

fn hold_keyword() -> Keyword {
    Keyword::parse(HOLD_KEYWORD).expect("valid hold keyword")
}

/// The keywords a held Email is created with.
pub(super) fn hold_keywords(message_id: &str, mailbox: &MailboxId) -> [Keyword; 2] {
    [
        hold_keyword(),
        digest_keyword(&created_digest(message_id, mailbox), &Carrier::Unknown),
    ]
}

/// The keywords an Email is imported held with, from the message in `blob`.
pub(super) fn imported_hold_keywords(blob: &BlobId, mailbox: &MailboxId) -> [Keyword; 2] {
    [
        hold_keyword(),
        digest_keyword(&imported_digest(blob, mailbox), &Carrier::Unknown),
    ]
}

/// Turn the stored draft `id` into a held Email. Drafts is set rather than
/// assumed, so a draft filed elsewhere, or moved since it was read, still
/// verifies as held and leaves Drafts again when the send resolves.
pub(super) fn hold_stored(
    patch: &mut EmailPatch,
    id: &EmailId,
    drafts: &MailboxId,
    carrier: &Carrier,
) {
    patch
        .mailbox_id(drafts, true)
        .keyword(&draft_keyword(), false)
        .keyword(&hold_keyword(), true)
        .keyword(&digest_keyword(&stored_digest(id, drafts), carrier), true);
}

fn draft_keyword() -> Keyword {
    Keyword::parse(DRAFT_KEYWORD).expect("valid standard keyword")
}

/// The Email's scheduled-send operation markers: the claims of
/// `schedule_claim`, which protect the Email while a queue operation is
/// active or its outcome still needs reconciliation.
pub(in crate::sync) fn operation_markers(email: &Email) -> Vec<Keyword> {
    email
        .keywords()
        .into_iter()
        .filter(|keyword| is_operation_marker(keyword))
        .map(|keyword| Keyword::parse(keyword).expect("decoded Email keyword"))
        .collect()
}

/// The properties a hold is verified from.
pub(super) fn hold_properties() -> [Property; 5] {
    [
        Property::Id,
        Property::BlobId,
        Property::Keywords,
        Property::MailboxIds,
        Property::MessageId,
    ]
}

/// Whether an Email carries the fixed hold keyword, verified or not. Every
/// draft door refuses such an Email: it backs a send, edited through cancel
/// or reschedule, never as a draft.
pub(in crate::sync) fn carries_hold(email: &Email) -> bool {
    email
        .keywords()
        .iter()
        .any(|keyword| keyword.eq_ignore_ascii_case(HOLD_KEYWORD))
}

/// A verified hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Hold {
    pub(super) digest: String,
    /// The mailbox the hold is kept in.
    pub(super) drafts: MailboxId,
    /// [`Carrier::Unknown`] under a claim, which has its own evidence.
    pub(super) carrier: Carrier,
}

/// Verify an Email's hold: the hold keyword present, and a digest, in a
/// keyword of its own or in a claim, that the Email's id, its blob or its one
/// Message-ID reproduces with one of the mailboxes it is in now.
pub(super) fn verified(email: &Email) -> Option<Hold> {
    let keywords = email.keywords();
    if !keywords.contains(&HOLD_KEYWORD) {
        return None;
    }
    // The carrier `digest` is stated with. Two that differ name none.
    let states = |digest: &str| {
        let mut stated = keywords.iter().filter_map(|keyword| {
            parse_digest(keyword)
                .filter(|(stated, _)| *stated == digest)
                .map(|(_, carrier)| carrier)
        });
        match (stated.next(), stated.next()) {
            (Some(carrier), None) => Some(carrier),
            (None, _) => keywords
                .iter()
                .any(|keyword| {
                    Claim::parse(keyword)
                        .is_some_and(|claim| claim.digest.as_deref() == Some(digest))
                })
                .then_some(Carrier::Unknown),
            _ => Some(Carrier::Unknown),
        }
    };
    let message_id = match email.message_id() {
        Some([message_id]) => Some(message_id),
        _ => None,
    };
    email.mailbox_ids().into_iter().find_map(|mailbox| {
        let created = message_id.map(|message_id| created_digest(message_id, mailbox));
        let stored = email.id().map(|id| stored_digest(id, mailbox));
        let imported = email.blob_id().map(|blob| imported_digest(blob, mailbox));
        [created, stored, imported]
            .into_iter()
            .flatten()
            .find_map(|digest| {
                states(&digest).map(|carrier| Hold {
                    digest,
                    drafts: mailbox.clone(),
                    carrier,
                })
            })
    })
}

/// Remove the unclaimed hold of a send that went out: a final submission and
/// no pending one names it. The state it is written under is read before
/// that evidence, which also permits retiring the draft behind the payload
/// first. An unsubmitted hold proves nothing about its draft and touches
/// neither.
pub(super) async fn settle_sent(
    owner: &SubmissionAccount,
    mail: &MailAccount,
    id: &EmailId,
    lost: &mut Lost,
) -> Result<bool, crate::Error> {
    for _ in 0..ATTEMPTS {
        let Some(seen) = super::schedule_claim::read(mail, id).await? else {
            return Ok(false);
        };
        let Some(hold) = seen.hold.as_ref().filter(|_| seen.is_free() && !seen.draft) else {
            return Ok(false);
        };
        if standing(owner, id).await? != Standing::Final {
            return Ok(false);
        }
        let drafts = Some(&hold.drafts);
        match settle_source(mail, &seen.links, id, drafts, &seen.state, lost).await {
            Settled::Clear => {}
            Settled::Moved if lost.throttled() => return Ok(false),
            Settled::Moved => continue,
            Settled::Stays | Settled::Unproven => return Ok(false),
        }
        match remove_sent(mail, &seen, &hold.drafts).await {
            Err(error) if is_state_mismatch(&error) => {}
            written => return written.map(|_| true),
        }
    }
    Ok(false)
}

/// Remove the payload of a send that went out, under the state it was read
/// at: destroyed when `drafts` alone contains it, else released into the
/// other mailboxes it was filed in.
pub(super) async fn remove_sent(
    mail: &MailAccount,
    seen: &Scheduled,
    drafts: &MailboxId,
) -> Result<Retired, crate::Error> {
    if !seen.only_in(drafts) {
        let member = seen.is_in(drafts).then_some(drafts);
        return seen
            .write(mail, |patch| {
                super::retire::unfile(patch, member);
                seen.forget(patch);
            })
            .await
            .map(|()| Retired::Kept);
    }
    execute(mail, Guard::Exact(&seen.state), || {
        Ok(EmailSet::new().destroy([seen.id.clone()]))
    })
    .await?
    .destroyed(&seen.id)
    .map(|()| Retired::Gone)
}

/// What the submissions naming an Email say about its message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Standing {
    /// No pending or final submission names it.
    Unlisted,
    /// At least one names it, and every one of them is final.
    Final,
    /// One is pending, or may be.
    Waiting,
}

/// Read whether the message of `id` went out, before its Email is removed.
///
/// A server may filter `undoStatus` by the value it stored when it accepted
/// a submission and compute the one `EmailSubmission/get` answers. Stalwart
/// up to 0.15.5 at least stores `final` for a schedule that waits in its
/// queue, and a removal on that answer would destroy a message nobody has
/// been sent. So the query only leaves out canceled submissions, and the rows
/// decide. Another client can submit the Email again while they are read:
/// `Final` needs the same submissions to be all there are afterwards.
pub(super) async fn standing(
    owner: &SubmissionAccount,
    id: &EmailId,
) -> Result<Standing, crate::Error> {
    let named = live_ids(owner, id).await?;
    if named.is_empty() {
        return Ok(Standing::Unlisted);
    }
    let wanted: Vec<_> = named.iter().cloned().collect();
    for ids in wanted.chunks(owner.limits.max_objects_in_get.get()) {
        let rows = owner
            .call(EmailSubmissionGet::new().ids(ids.to_vec()))
            .await?;
        for submission in ids {
            let sent = matches!(
                rows.answer(submission, |row| row.id() == Some(submission)),
                crate::core::answer::IdAnswer::Ok(row)
                    if matches!(row.undo_status(), Some(UndoStatus::Final))
                        && row.email_id() == Some(id)
            );
            if !sent {
                return Ok(Standing::Waiting);
            }
        }
    }
    Ok(if live_ids(owner, id).await? == named {
        Standing::Final
    } else {
        Standing::Waiting
    })
}

/// Every pending or final submission naming `id`.
async fn live_ids(
    owner: &SubmissionAccount,
    id: &EmailId,
) -> Result<HashSet<EmailSubmissionId>, crate::Error> {
    // More than one, or the query would not be asked for its total.
    let limit = owner.limits.max_objects_in_get.get().max(2);
    let found = super::draft_update::live_submissions(owner, id, limit).await?;
    let ids: HashSet<_> = found.ids().iter().cloned().collect();
    if found.position() != 0
        || found.total().unwrap_or_default() != found.ids().len()
        || ids.len() != found.ids().len()
    {
        return Err(crate::Error::MissingResponseField(
            "an EmailSubmission/query page listing every submission of the Email",
        ));
    }
    Ok(ids)
}

/// Whether a submission in `status` names `id`, by the server's own filter,
/// which can tell a canceled submission from any other and no more
/// ([`standing`]). An empty answer proves
/// absence only as the complete first page; anything else fails closed,
/// which for every caller means "leave the Email alone".
pub(super) async fn named_by(
    owner: &SubmissionAccount,
    id: &EmailId,
    status: UndoStatus,
) -> Result<bool, crate::Error> {
    use crate::email_submission::query::Filter;
    let found = owner
        .call(
            crate::email_submission::EmailSubmissionQuery::new()
                .filter(crate::core::query::Filter::and([
                    crate::core::query::Filter::from(Filter::email_ids([id.clone()])),
                    crate::core::query::Filter::from(Filter::undo_status(status)),
                ]))
                .limit(1),
        )
        .await?;
    if !found.ids().is_empty() {
        return Ok(true);
    }
    if found.position() != 0
        || found.limit() == Some(0)
        || found.total().is_some_and(|total| total > 0)
    {
        return Err(crate::Error::MissingResponseField(
            "an EmailSubmission/query page that can prove no submission names the Email",
        ));
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn email(value: serde_json::Value) -> Email {
        serde_json::from_value(value).expect("email row")
    }

    fn held_row(message_id: &str, mailbox: &str) -> serde_json::Value {
        let [hold, digest] = hold_keywords(message_id, &MailboxId::new(mailbox));
        serde_json::json!({
            "id": "e1",
            "keywords": {hold.as_str(): true, digest.as_str(): true, "$seen": true},
            "mailboxIds": {mailbox: true},
            "messageId": [message_id],
        })
    }

    /// A stored draft held in place is bound to its own id, whatever its
    /// Message-IDs, and a copy under another id does not verify.
    #[test]
    fn a_stored_draft_is_held_under_its_own_id() {
        let mut patch = EmailPatch::default();
        hold_stored(
            &mut patch,
            &EmailId::new("e1"),
            &MailboxId::new("drafts"),
            &Carrier::Unknown,
        );
        let patch = serde_json::to_value(&patch).unwrap();
        assert_eq!(patch["mailboxIds/drafts"], true);
        assert_eq!(patch["keywords/$draft"], serde_json::Value::Null);
        let keywords: serde_json::Map<_, _> = patch
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, value)| *value == true)
            .filter_map(|(path, value)| {
                Some((path.strip_prefix("keywords/")?.to_owned(), value.clone()))
            })
            .collect();
        for (id, held) in [("e1", true), ("e2", false)] {
            let row = email(serde_json::json!({
                "id": id,
                "keywords": keywords,
                "mailboxIds": {"projects": true, "drafts": true},
            }));
            assert_eq!(verified(&row).is_some(), held, "{id}");
        }
    }

    #[test]
    fn only_an_email_reproducing_its_digest_is_held() {
        assert!(verified(&email(held_row("m@example.test", "drafts"))).is_some());

        // Moved: another mailbox no longer reproduces the digest.
        let mut moved = held_row("m@example.test", "drafts");
        moved["mailboxIds"] = serde_json::json!({"sent": true});
        assert!(verified(&email(moved)).is_none());
        // Filed into a second mailbox: still held in Drafts.
        let mut filed = held_row("m@example.test", "drafts");
        filed["mailboxIds"] = serde_json::json!({"drafts": true, "sent": true});
        let hold = verified(&email(filed)).expect("held where it was created");
        assert_eq!(hold.drafts, MailboxId::new("drafts"));
        // The keywords copied onto another message.
        let mut copied = held_row("m@example.test", "drafts");
        copied["messageId"] = serde_json::json!(["other@example.test"]);
        assert!(verified(&email(copied)).is_none());
        // The fixed keyword stripped.
        let mut stripped = held_row("m@example.test", "drafts");
        stripped["keywords"]
            .as_object_mut()
            .unwrap()
            .remove(HOLD_KEYWORD);
        assert!(verified(&email(stripped)).is_none());
    }

    /// An imported message is bound to its blob, whatever its Message-IDs. A
    /// server that repaired it answers another blob, and nothing is proven.
    #[test]
    fn an_imported_email_is_held_under_its_blob() {
        let [hold, digest] =
            imported_hold_keywords(&BlobId::new("Blob-1"), &MailboxId::new("drafts"));
        for (blob, held) in [("Blob-1", true), ("blob-1", false)] {
            let row = email(serde_json::json!({
                "id": "e1",
                "blobId": blob,
                "keywords": {hold.as_str(): true, digest.as_str(): true},
                "mailboxIds": {"drafts": true},
            }));
            let verified = verified(&row);
            assert_eq!(verified.is_some(), held, "{blob}");
            if let Some(hold) = verified {
                assert_eq!(hold.carrier, Carrier::Unknown);
            }
        }
    }

    /// The carrier reads back from the keyword, a fresh hold states none, and
    /// two that disagree state none either.
    #[test]
    fn a_hold_names_its_carrier() {
        let submission = EmailSubmissionId::new("Sub-1");
        let digest = created_digest("m@example.test", &MailboxId::new("drafts"));
        let marked = |marks: &[Keyword]| {
            let mut row = held_row("m@example.test", "drafts");
            let mut keywords = serde_json::json!({HOLD_KEYWORD: true});
            for mark in marks {
                keywords[mark.as_str()] = true.into();
            }
            row["keywords"] = keywords;
            verified(&email(row)).expect("held").carrier
        };
        let carriers = [
            Carrier::Accepted,
            Carrier::named(&submission),
            Carrier::Unknown,
        ];
        for carrier in &carriers {
            let mark = digest_keyword(&digest, carrier);
            assert_eq!(marked(std::slice::from_ref(&mark)), *carrier);
            assert_eq!(unnamed(&mark), digest_keyword(&digest, &Carrier::Accepted));
        }
        assert_eq!(
            marked(
                &carriers
                    .clone()
                    .map(|carrier| digest_keyword(&digest, &carrier))
            ),
            Carrier::Unknown
        );
        let unread = Keyword::parse(format!("{DIGEST_PREFIX}{digest}-someone")).unwrap();
        assert_eq!(marked(&[unread]), Carrier::Unknown);
        assert!(carriers.iter().all(|carrier| carrier.admits(&submission)));
        let other = EmailSubmissionId::new("sub-1");
        assert!(!Carrier::named(&submission).admits(&other));
    }

    #[test]
    fn the_digest_keyword_is_lowercase_and_keeps_message_id_case() {
        let mailbox = MailboxId::new("drafts");
        let lower = created_digest("a@example.test", &mailbox);
        let upper = created_digest("A@example.test", &mailbox);
        assert_ne!(lower, upper);
        assert_eq!(lower, lower.to_ascii_lowercase());
    }
}
