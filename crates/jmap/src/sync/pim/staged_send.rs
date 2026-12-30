//! The staging Email a restamped JMAP `draft_send` submits in place of the
//! stored draft.
//!
//! RFC 8621 section 4.6 makes a stored Email immutable apart from its
//! keywords and mailboxes, so a draft cannot be sent with a Date it does not
//! already carry. When the caller supplies the instant the user pressed Send,
//! `draft_send` downloads the draft, splices a `Date` for that instant and a
//! fresh `Message-ID` into its header block, and imports the result as a
//! staging Email: outside the draft lifecycle (no `$draft`), in Drafts, and
//! carrying the draft's linkage keyword ([`staging_keyword`]). The import and
//! the submission of the staging Email travel in ONE request, the import
//! guarded by the Email state the eligibility read proved the draft live at,
//! the submission by the EmailSubmission state read before that. The draft
//! itself is left untouched until the send is accepted, then retired
//! (`retire`): destroyed when Drafts is all it was filed in, else taken out
//! of Drafts and marked consumed. The staging Email inherits none of the
//! draft's filings, so a message filed in another folder stays the message
//! the user put there, with its stored Date. It does inherit the draft's own
//! keywords, as the guarded import found them ([`import_keywords`]).
//!
//! An immediate send that declined its Sent copy marks the staging Email with
//! [`DECLINED_KEYWORD`] on acceptance. That moves the Email state, as the
//! Sent move does for a filed send, so a door that read the staging Email
//! before the acceptance loses its guard; and it records what the send asked
//! for, so a later call completes it by that and never by its own argument.
//! The staging Email is removed only after the draft was retired: until then
//! it is the only proof the message went out. A scheduled declined send
//! imports the staging Email held (`held_send`). When it inherits keywords of
//! the draft, [`DECLINED_KEYWORD`] is imported and acceptance takes it off
//! (the hold already says the copy was declined): the Email state moves as
//! before, even on a server that limits the keywords of an Email. With none
//! inherited the import asks for no more keywords than the send needs, and
//! acceptance adds the marker.
//!
//! A schedule can stand beside a draft whose retirement failed. So the
//! staging Email of a scheduled send also names its draft
//! ([`source_keyword`]), and the doors that return such a payload to Drafts,
//! or remove a sent one, retire the draft first ([`settle_source`]). The
//! linkage keyword cannot serve: it is one-way, and hashing the ids of the
//! account's drafts misses a draft another device moved away and unflagged,
//! which a stale flag write can make sendable again once the payload that
//! proves its send is gone. Nor does it say which account it was made in,
//! while ids may coincide between accounts and a copied Email keeps its
//! keywords.
//!
//! Why this shape and not a claim on the draft: a claim (keyword plus
//! `$draft` cleared) that exists before the staging Email does cannot be told
//! apart from an abandoned one, so recovery either restores a live attempt's
//! claim (and the message goes out twice) or never restores (and a crash
//! strands the draft where every door refuses it). Here the draft stays a
//! live draft throughout, and the evidence a later call needs lives on the
//! server, keyed by the draft's own id.
//!
//! The rules every door keeps:
//!
//! - **A staging Email is submitted only by the request that imported it.**
//!   No call reuses another's staging Email: one that is still unsubmitted
//!   after its request finished will never be submitted, so destroying it is
//!   always safe, and when it is in flight its creation reference fails to
//!   resolve and nothing is sent.
//! - **A staging Email filed outside Drafts belongs to the user.** No draft
//!   door destroys it, nor one a cancelled schedule returned as a draft. One
//!   under a reschedule or cancel claim refuses the door: the draft must not
//!   go out, or its payload disappear, while that claim is being settled.
//! - **Every door reconciles linked staging Emails.** `draft_send` reads them
//!   before the draft itself: a pending or final submission naming one means
//!   the message already went out (or is scheduled), and the call completes
//!   that send - retiring the draft if it survives - instead of sending
//!   again. That also makes a send whose answer was lost, or whose caller
//!   died before recording it, finish on the outbox's next replay.
//!   `draft_update` refuses a draft with a submitted staging Email;
//!   `draft_discard` treats the draft as the leftover of a real send and
//!   removes it. Both remove unsubmitted staging Emails first. That moves the
//!   Email state they read the draft at, so their own guarded write fails and
//!   their checks run again; an import their lookup missed does the same.
//! - All `draft_send` paths serialize on EmailSubmission state, as the direct
//!   path always has: whoever submits first moves it, and the loser's re-read
//!   finds the winner's submission on the draft or on a linked staging Email.
//!
//! Accepted limits, shared with the direct path unless stated: a server that
//! discards an accepted submission leaves nothing for the query to find; a
//! non-bifrost client sending the draft is not fenced; and, specific to the
//! staging Email, if its Sent filing fails AND a concurrent `draft_discard`
//! or `draft_update` destroys it in the gap between that door's submission
//! query and its guarded destroy, the evidence of the send is erased with it
//! and a surviving draft could be sent again. That is the same window
//! `discard_created_send_email` documents for every send cleanup.

use super::draft_update::{email_submitted, message_scope};
use super::submission::{SendCleanup, discard_created_send_email};
use super::{MailAccount, SubmissionAccount, to_acct_err};
use crate::core::id::ObjectState;
use crate::email::keyword::Keyword;
use crate::email::{DRAFT_KEYWORD, Email, EmailGet, EmailId, Property};
use crate::mailbox::MailboxId;
use bifrost_types::{
    AccountError, AccountOperation, CompensationOutcome, FolderRole, UnsupportedReason,
};

/// The prefix of a draft's linkage keyword. Its suffix is the lowercase hex
/// SHA-256 of the draft's native id: RFC 8621 keywords are case-insensitive
/// and servers return them lowercased, while Email ids are case-sensitive,
/// so the id cannot be embedded as written.
const STAGING_KEYWORD_PREFIX: &str = "$bifrost-sent-for-";

/// The prefix of the keyword naming the draft the staging Email of a scheduled
/// send replaced: 16 hex digits binding the account, then the lowercase hex of
/// the draft's native id, which survives the case folding of keywords and can
/// be decoded again.
const SOURCE_KEYWORD_PREFIX: &str = "$bifrost-source-";

/// Set on a staging Email whose caller declined a Sent copy: by acceptance
/// of the send, or until acceptance on a held one that inherited keywords (module doc).
const DECLINED_KEYWORD: &str = "$bifrost-copy-declined";

/// Staging Emails one draft may have before the lookup fails closed. A
/// draft normally has none or one; more mean repeated crashes or refusals,
/// and a list the server truncated cannot prove absence.
const STAGING_QUERY_LIMIT: usize = 16;

/// The keyword linking every staging Email to the draft it was made from.
pub(super) fn staging_keyword(source: &EmailId) -> Keyword {
    use sha2::Digest;
    use std::fmt::Write;
    let digest = sha2::Sha256::digest(source.as_str().as_bytes());
    let mut keyword = String::with_capacity(STAGING_KEYWORD_PREFIX.len() + 64);
    keyword.push_str(STAGING_KEYWORD_PREFIX);
    for byte in digest {
        let _ = write!(keyword, "{byte:02x}");
    }
    Keyword::parse(&keyword).expect("a prefix and lowercase hex form a valid keyword")
}

/// The keyword naming the draft of a scheduled staging Email in `mail`, or
/// `None` when the id does not fit in a keyword (over 111 octets). Without it
/// no door could find a draft left beside its schedule, so such a draft is
/// scheduled itself and keeps its stored Date, as a DKIM-signed one does.
pub(super) fn source_keyword(mail: &MailAccount, source: &EmailId) -> Option<Keyword> {
    use sha2::Digest;
    use std::fmt::Write;
    let mut hasher = sha2::Sha256::new();
    hasher.update(mail.id_str().as_bytes());
    hasher.update([0]);
    hasher.update(source.as_str().as_bytes());
    let mut keyword = String::from(SOURCE_KEYWORD_PREFIX);
    for byte in &hasher.finalize()[..8] {
        let _ = write!(keyword, "{byte:02x}");
    }
    keyword.push('-');
    for byte in source.as_str().bytes() {
        let _ = write!(keyword, "{byte:02x}");
    }
    Keyword::parse(&keyword).ok()
}

pub(super) fn declined_keyword() -> Keyword {
    Keyword::parse(DECLINED_KEYWORD).expect("valid staging keyword")
}

/// The hold of a scheduled send that declined its Sent copy.
pub(super) struct HeldImport<'a> {
    pub(super) message_id: &'a str,
    pub(super) drafts: &'a MailboxId,
}

/// The keywords the staging Email of `draft` is imported with: the draft's
/// own, so the Sent copy, or a payload a cancel returns to Drafts, has the
/// flags the user set, as a draft sent as stored has; `$seen`; and the
/// markers of this send. `inherit` off leaves the draft's own out, for a
/// server that refused them ([`refused_for_keywords`]).
/// `source` is [`source_keyword`], for a scheduled send.
pub(super) fn import_keywords(
    draft: &Email,
    draft_id: &EmailId,
    inherit: bool,
    source: Option<Keyword>,
    held: Option<HeldImport<'_>>,
) -> Vec<Keyword> {
    let mut keywords = vec![
        staging_keyword(draft_id),
        Keyword::parse("$seen").expect("valid standard keyword"),
    ];
    keywords.extend(source);
    if let Some(held) = held {
        keywords.extend(super::held_send::hold_keywords(
            held.message_id,
            held.drafts,
        ));
        if inherit {
            keywords.push(declined_keyword());
        }
    }
    if inherit {
        keywords.extend(
            crate::sync::mail_set::inherited_keywords(draft)
                .filter(|keyword| keyword.as_str() != DRAFT_KEYWORD),
        );
    }
    keywords
}

/// Whether the server refused an import for the keywords it was given and
/// nothing else.
pub(super) fn refused_for_keywords(error: &crate::Error) -> bool {
    use crate::core::set::SetErrorType;
    let crate::Error::Set(error) = error else {
        return false;
    };
    match error.error_type() {
        SetErrorType::TooManyKeywords => true,
        SetErrorType::InvalidProperties => error.properties().is_some_and(|properties| {
            !properties.is_empty()
                && properties
                    .iter()
                    .all(|property| property == "keywords" || property.starts_with("keywords/"))
        }),
        _ => false,
    }
}

/// Whether the send this staging Email carried declined its Sent copy.
pub(super) fn declined(email: &Email) -> bool {
    super::held_send::carries_hold(email) || email.keywords().contains(&DECLINED_KEYWORD)
}

/// Every keyword tying an Email to the staged send it carried. A payload
/// returned to Drafts loses them: it is an ordinary draft from then on.
pub(super) fn link_keywords(email: &Email) -> Vec<Keyword> {
    email
        .keywords()
        .into_iter()
        .filter(|keyword| {
            keyword.starts_with(STAGING_KEYWORD_PREFIX)
                || keyword.starts_with(SOURCE_KEYWORD_PREFIX)
                || *keyword == DECLINED_KEYWORD
        })
        .map(|keyword| Keyword::parse(keyword).expect("decoded Email keyword"))
        .collect()
}

/// The draft the Email of a schedule was sent in place of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Source {
    /// The Email is its own message: no staged send made it.
    Itself,
    Draft(EmailId),
    /// Linked to a draft its keywords do not name provably.
    Unproven,
}

/// Read the draft `links`, the keywords of `payload`, name. The name gives
/// authority over another Email, so it counts only when it is the single one,
/// was made in this account, is not the payload itself, and reproduces the
/// single linkage keyword.
pub(super) fn source_of(mail: &MailAccount, links: &[Keyword], payload: &EmailId) -> Source {
    let with = |prefix: &str| {
        links
            .iter()
            .filter(|link| link.as_str().starts_with(prefix))
            .collect::<Vec<_>>()
    };
    let named = with(SOURCE_KEYWORD_PREFIX);
    let linked = with(STAGING_KEYWORD_PREFIX);
    match (&named[..], &linked[..]) {
        ([], []) => Source::Itself,
        ([name], [link]) => name
            .as_str()
            .rsplit_once('-')
            .and_then(|(_, hex)| decode_id(hex))
            .filter(|source| source != payload)
            .filter(|source| source_keyword(mail, source).as_ref() == Some(*name))
            .filter(|source| staging_keyword(source) == **link)
            .map_or(Source::Unproven, Source::Draft),
        _ => Source::Unproven,
    }
}

fn decode_id(hex: &str) -> Option<EmailId> {
    if hex.is_empty()
        || !hex.len().is_multiple_of(2)
        || !hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).ok())
        .collect::<Option<Vec<_>>>()?;
    String::from_utf8(bytes).ok().map(EmailId::new)
}

/// Whether `links` are those of a schedule's staging Email, the only kind
/// that names its draft. The working copy of an immediate send is not: that
/// send may still be about to remove it.
pub(super) fn is_schedules(links: &[Keyword]) -> bool {
    links
        .iter()
        .any(|link| link.as_str().starts_with(SOURCE_KEYWORD_PREFIX))
}

/// Whether a draft is left behind a payload.
pub(super) enum Settled {
    /// None, as of the Email state asked about.
    Clear,
    /// The payload is linked to a draft it does not prove. None was touched.
    Unproven,
    /// One was retired, or the state moved: read the payload again.
    Moved,
    /// One is or may be left, and it could not be retired.
    Stays,
}

/// Retire the draft behind the payload `payload`, whose keywords include
/// `links`, so that restoring or removing the payload never leaves two drafts
/// of one message, nor a draft whose send left no trace. The caller proved at
/// `state` that the payload is its to settle and that it was submitted: a
/// payload's existence alone does not say its draft was ever sent.
///
/// A link that proves no draft (a payload of bifrost 0.2, a copy from another
/// account, contradicting keywords) retires none. A withdrawn payload is
/// returned all the same: an extra draft costs the user less than a lost or a
/// stuck one. A sent payload stays, because its link is what keeps a
/// surviving draft from being sent again.
pub(super) async fn settle_source(
    mail: &MailAccount,
    links: &[Keyword],
    payload: &EmailId,
    drafts: Option<&MailboxId>,
    state: &ObjectState<Email>,
) -> Settled {
    use super::retire::{RetiredAt, retire_at};
    let draft = match source_of(mail, links, payload) {
        Source::Itself => return Settled::Clear,
        Source::Unproven => return Settled::Unproven,
        Source::Draft(draft) => draft,
    };
    match retire_at(mail, &draft, drafts, state).await {
        RetiredAt::Already => Settled::Clear,
        RetiredAt::Moved => Settled::Moved,
        RetiredAt::Stays => Settled::Stays,
    }
}

/// A linked staging Email no pending or final submission names.
pub(super) enum Unsubmitted {
    /// A reschedule or cancel claim is on it: its send is not settled.
    Busy,
    Gone,
    /// The user's: in another mailbox than Drafts alone, or a draft again
    /// (a cancelled schedule returned it). Never destroyed. `in_flight`:
    /// imported so recently that its request may still submit it, which
    /// nothing but destroying it could prevent.
    Kept {
        in_flight: bool,
    },
    /// Its request ended without submitting it. `state` is the Email state
    /// that shows it in Drafts and nowhere else.
    Leftover {
        state: ObjectState<Email>,
    },
}

/// Classify a staging Email the caller found no submission for. `drafts` is
/// the Drafts mailbox, when known; without it nothing is a leftover. An
/// import and its submission travel in one request, so one older than
/// [`IN_FLIGHT`] will never be submitted; its import stamped `receivedAt`.
pub(super) async fn unsubmitted(
    mail: &MailAccount,
    staging: &EmailId,
    drafts: Option<&MailboxId>,
) -> Result<Unsubmitted, crate::Error> {
    let read = mail
        .call(EmailGet::new().ids([staging.clone()]).properties([
            Property::Id,
            Property::Keywords,
            Property::MailboxIds,
            Property::ReceivedAt,
        ]))
        .await?;
    let state = read.state().clone();
    let email = match read.answer(staging, |email| email.id() == Some(staging)) {
        crate::core::answer::IdAnswer::NotFound(_) => return Ok(Unsubmitted::Gone),
        answer => answer.into_result(staging.as_str(), read.answer_context)?,
    };
    if !email.has_keywords() {
        return Err(crate::Error::MissingResponseField("Email/get.keywords"));
    }
    if !super::held_send::operation_markers(email).is_empty() {
        return Ok(Unsubmitted::Busy);
    }
    if !state.as_str().is_empty()
        && !email.keywords().contains(&DRAFT_KEYWORD)
        && drafts.is_some_and(|drafts| super::retire::only_in(email, drafts))
    {
        return Ok(Unsubmitted::Leftover { state });
    }
    let age = email.received_at().and_then(|imported| {
        jiff::Timestamp::now()
            .as_second()
            .checked_sub(imported)
            .and_then(|age| u64::try_from(age).ok())
    });
    Ok(Unsubmitted::Kept {
        // An unreadable or future import time proves nothing has ended.
        in_flight: age.is_none_or(|age| age < IN_FLIGHT.as_secs()),
    })
}

/// How long after its import a staging Email may still be submitted by the
/// request that imported it, clock skew allowed for.
const IN_FLIGHT: std::time::Duration = std::time::Duration::from_secs(3600);

/// The refusal of a draft door whose draft has a send still being settled.
pub(super) fn unsettled(op: AccountOperation) -> AccountError {
    crate::sync::error::concurrency_conflict(
        op,
        "a send of this draft is still being settled; try again".to_owned(),
    )
}

/// Every Email carrying the draft's linkage keyword, other than the draft.
/// Fails closed unless the answer is the complete first page: a capped or
/// offset page cannot prove that no other staging Email exists.
pub(super) async fn linked_stagings(
    mail: &MailAccount,
    source: &EmailId,
) -> Result<Vec<EmailId>, crate::Error> {
    let found = mail
        .call(
            crate::email::EmailQuery::new()
                .filter(crate::email::query::Filter::has_keyword(staging_keyword(
                    source,
                )))
                .limit(STAGING_QUERY_LIMIT)
                .calculate_total(true),
        )
        .await?;
    let complete = found.position() == 0
        && found.total() == Some(found.ids().len())
        && found
            .limit()
            .is_none_or(|limit| found.ids().len() < limit.max(1));
    if !complete {
        return Err(crate::Error::MissingResponseField(
            "an Email/query page that lists every staging Email of the draft",
        ));
    }
    Ok(found
        .into_ids()
        .into_iter()
        .filter(|id| id != source)
        .collect())
}

/// The draft's raw message with its `Date` set to `date` and a fresh
/// `Message-ID`, or `None` when the draft must go out byte for byte: a
/// DKIM-signed draft keeps its bytes, as IMAP and Gmail keep them, since a
/// rewritten header would break the signature. The fresh Message-ID is what
/// lets the import through: RFC 8621 section 4.8 lets a server refuse an
/// import that duplicates an existing Message-ID.
pub(super) fn restamped(
    raw: &[u8],
    date: jiff::Timestamp,
    message_id: &str,
) -> Result<Option<Vec<u8>>, StampRefusal> {
    let headers = super::submission::raw_header_block(raw);
    if headers.get("DKIM-Signature").is_some() {
        return Ok(None);
    }
    let date = bifrost_mime::format_rfc5322_date(date).map_err(StampRefusal::Render)?;
    let fields = super::draft_edit::written_header_fields(
        &bifrost_types::DraftPatch::default(),
        message_id,
        &date,
    )
    .map_err(StampRefusal::Render)?;
    super::draft_edit::splice_headers(raw, &["Date", "Message-ID"], &fields)
        .map(Some)
        .map_err(StampRefusal::Malformed)
}

/// Why a draft could not be restamped. Nothing was written.
#[derive(Debug)]
pub(super) enum StampRefusal {
    /// The header writer refused a field.
    Render(AccountError),
    /// The stored header block cannot be rewritten safely.
    Malformed(&'static str),
}

/// Before `draft_update` or `draft_discard` touches a draft: settle every
/// staging Email linked to it.
///
/// A staging Email with a pending or final submission means the message went
/// out from this draft: `draft_update` refuses (an Outlook user does not edit
/// a message that was sent), `draft_discard` proceeds, since the draft is
/// the leftover a failed post-send retirement reported. One under a claim
/// refuses the door with a retryable conflict. A leftover is removed through
/// the send cleanup, guarded by the state of the read that classified it, so
/// a filing made since keeps it; one the cleanup keeps refuses the door the
/// same way. Anything else is the user's own and stays, though one filed
/// elsewhere refuses the door while its request may still submit it. A staging Email
/// imported or removed after the door read the draft moved the Email state,
/// so the door's own guarded write fails rather than slipping past it.
pub(super) async fn settle_stagings(
    mail: &MailAccount,
    submission: Option<&SubmissionAccount>,
    source: &EmailId,
    op: AccountOperation,
) -> Result<(), AccountError> {
    let Some(submission) = submission else {
        return Ok(());
    };
    // Reads before any write: retrying them cannot send or save anything.
    let read_error = |error: crate::Error| {
        to_acct_err(op)(error)
            .into_builder()
            .idempotency_override(true)
            .try_build()
            .expect("valid staging read error")
    };
    // Resolved once, and only when a staging Email is left to classify.
    let mut drafts: Option<Option<MailboxId>> = None;
    for staging in linked_stagings(mail, source).await.map_err(read_error)? {
        if email_submitted(submission, &staging)
            .await
            .map_err(read_error)?
        {
            if op == AccountOperation::DraftDiscard {
                continue;
            }
            return Err(crate::sync::error::unsupported_error(
                op,
                Some(message_scope(mail, source)),
                UnsupportedReason::RequestShape,
                "the message was already sent from this draft",
            ));
        }
        let drafts = match &drafts {
            Some(drafts) => drafts,
            None => drafts.insert(
                super::containers::role_mailboxes(mail, &[FolderRole::Drafts], op)
                    .await?
                    .remove(&FolderRole::Drafts),
            ),
        };
        let state = match unsubmitted(mail, &staging, drafts.as_ref())
            .await
            .map_err(read_error)?
        {
            // An edit saved now must not be followed by the old text going out.
            Unsubmitted::Busy | Unsubmitted::Kept { in_flight: true } => {
                return Err(unsettled(op));
            }
            Unsubmitted::Gone | Unsubmitted::Kept { in_flight: false } => continue,
            Unsubmitted::Leftover { state } => state,
        };
        match discard_created_send_email(mail, submission, &staging, Some(&state)).await {
            SendCleanup::Ran(CompensationOutcome::Succeeded) => {}
            SendCleanup::Kept {
                submitted_elsewhere: true,
                ..
            } if op == AccountOperation::DraftDiscard => {}
            _ => return Err(unsettled(op)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_linkage_keyword_is_lowercase_and_distinguishes_ids_by_case() {
        let lower = staging_keyword(&EmailId::new("abc"));
        let upper = staging_keyword(&EmailId::new("ABC"));
        assert_ne!(lower.as_str(), upper.as_str());
        assert!(lower.as_str().starts_with(STAGING_KEYWORD_PREFIX));
        assert_eq!(lower.as_str(), lower.as_str().to_ascii_lowercase());
        assert!(lower.as_str().len() <= 255);
    }

    #[test]
    fn a_restamp_replaces_date_and_message_id_and_keeps_the_body() {
        let raw = b"From: a@example.test\r\nDate: Mon, 1 Jan 2001 00:00:00 +0000\r\nMessage-ID: <old@example.test>\r\nSubject: hi\r\n\r\nbody\r\n";
        let at = jiff::Timestamp::from_second(1_700_000_000).unwrap();
        let out = restamped(raw, at, "new@example.test")
            .expect("restampable")
            .expect("unsigned drafts are restamped");
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("Date: Tue, 14 Nov 2023 22:13:20 +0000"),
            "{text}"
        );
        assert!(text.contains("Message-ID: <new@example.test>"), "{text}");
        assert!(!text.contains("old@example.test"), "{text}");
        assert!(!text.contains("2001"), "{text}");
        assert!(text.contains("Subject: hi"), "{text}");
        assert!(text.ends_with("\r\n\r\nbody\r\n"), "{text}");
    }

    #[test]
    fn a_dkim_signed_draft_is_not_restamped() {
        let raw = b"DKIM-Signature: v=1; a=rsa-sha256; d=example.test; h=date\r\nFrom: a@example.test\r\n\r\nbody\r\n";
        let at = jiff::Timestamp::from_second(1_700_000_000).unwrap();
        assert!(matches!(restamped(raw, at, "new@example.test"), Ok(None)));
    }
}
