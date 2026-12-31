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
//! A send that declined its Sent copy imports the staging Email held
//! (`held_send`). The hold records what the send asked for, so a later call
//! completes it by that and never by its own argument, and it is removed only
//! once the send is final and the draft was retired: until then it is the
//! only proof the message went out.
//!
//! A server may forget an accepted submission (Stalwart lists none three days
//! after its send time), and a draft that outlived its send must not go out
//! again then. So the acceptance is written on the staging Email itself, by
//! the submission's own `onSuccessUpdateEmail`: it puts [`accepted_keyword`]
//! in place of the placeholder ([`placeholder_keyword`]), which the import
//! carries for that, so a server that limits the keywords of an Email and took
//! the import takes the patch. The patch also moves the Email state, so a door
//! that read the staging Email before the acceptance loses its guard. Where
//! the Email lies is no such evidence: the user files, archives and deletes
//! mail, sent or not.
//!
//! Accepted is not sent: another client may have cancelled the send. The
//! staging Email therefore names its submission as well (`held_send::Carrier`),
//! a held one in its digest keyword and a filed one in the accepted marker.
//! That name is known only after the create answered, so it is written where
//! it will be needed: on every hold, and on a filed Email whose draft could not
//! be retired (`declined::Accepted::record`) or whose schedule was moved.
//!
//! A queued send can stand beside a draft whose retirement failed. So a
//! staging Email, even for an immediate send that keeps its Sent copy,
//! also names its draft ([`source_keyword`]), and the doors that return such a payload to Drafts,
//! or remove a sent one, retire the draft first ([`settle_source`]). The
//! linkage keyword cannot serve: it is one-way, and hashing the ids of the
//! account's drafts misses a draft another device moved away and unflagged,
//! which a stale flag write can make sendable again once the payload that
//! proves its send is gone.
//!
//! An id is not enough to say which draft an Email was sent in place of. Ids
//! may coincide between accounts and servers, and a copied Email keeps its
//! keywords: after a mailbox moved to another server, everything ever sent
//! lies in Sent with markers that name old ids, and any later draft can get
//! one of them. Taking such an Email for the send of that draft destroys a
//! message nobody has sent. So the link hashes the account with the id, and
//! every staging Email also states a check of the draft's own bytes
//! ([`DraftCheck`]) from its import on: in the placeholder, the accepted marker
//! and the name of its draft. A door that finds a draft under the id compares
//! the check with it. If they differ, the Email is nothing to that draft, and
//! the draft the Email was made from is not in this account any more.
//!
//! The bytes, because a mismatch lets the draft go out, so whatever is compared
//! must never change where the send happened. A stored message cannot (RFC 8621
//! section 4.6). An identifier put on the draft as a keyword can be stripped by
//! any client that stores a list of flags, and the message would go out twice.
//! A blob id says nothing on a server that derives it from the Email id, and a
//! server upgrade may spell it differently. A `receivedAt` compared with that
//! of the staging Email compares two clocks. Naming the server fails too: a
//! mailbox usually moves with its host name.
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
//! - **A withdrawn payload and its draft are one message.** A held staging
//!   Email whose send was cancelled without a claim waits for the queue sweep
//!   to return it. If the draft is still there and the user sends, edits or
//!   discards it first, the payload must go before: every draft door removes
//!   it, or refuses. Otherwise the sweep would later offer a message that
//!   meanwhile went out, was changed or was thrown away. No sweep returns a
//!   filed one, so it stays where it is and only loses its relation to the
//!   draft (`Scheduled::detach`).
//! - **A payload is removed only while its draft is a live draft**, both read
//!   at the state the removal is guarded by. The draft is retired only while
//!   its payload stands (`retire`), so the two cannot both disappear.
//! - **Every door reconciles linked staging Emails.** `draft_send` reads them
//!   before the draft itself: a pending or final submission naming one means
//!   the message already went out (or is scheduled), and the call completes
//!   that send - retiring the draft if it survives - instead of sending
//!   again. That also makes a send whose answer was lost, or whose caller
//!   died before recording it, finish on the outbox's next replay, however
//!   late: once the submission is no longer listed, what the staging Email
//!   records decides ([`Fate`]).
//!   `draft_update` refuses a draft with a submitted staging Email;
//!   `draft_discard` treats the draft as the leftover of a real send and
//!   removes it. Both remove unsubmitted staging Emails first, once their
//!   request can no longer be running. That moves the Email state they read
//!   the draft at, so their own guarded write fails and their checks run
//!   again; an import their lookup missed does the same.
//! - All `draft_send` paths serialize on EmailSubmission state, as the direct
//!   path always has: whoever submits first moves it, and the loser's re-read
//!   finds the winner's submission on the draft or on a linked staging Email.
//!
//! Accepted limits. A server that discards an accepted submission leaves
//! nothing for the query to find, which the direct path cannot make up for.
//! Here it matters only when the acceptance patch was refused as well, or has
//! not run yet: such a staging Email cannot be told from one whose submission
//! was refused, and holding the draft back for it would block every resend
//! after a failed cleanup. The other doors take it for a leftover too, and
//! destroy it. A staging Email of bifrost 0.2 has no marker and is in the same
//! position. A non-bifrost client sending the draft is not fenced.
//!
//! A staging Email of bifrost 0.2, or one somebody stripped, states no check.
//! When a submission names it or a claim is on it, and the draft is there, the
//! two messages are compared whole, without the two fields a restamp replaces.
//! Where they differ (another draft's send, or an import the server repaired)
//! nothing tells which, and the doors refuse rather than lose the draft or send
//! it twice ([`Fate::Unproven`]), for as long as that submission is listed or
//! the claim stands. Any other one is removed as a leftover only if it compares
//! equal.
//!
//! The proof holds across a move that keeps the account id and the octets of
//! messages. A move that
//! rewrites a draft under the same id, between its send and the replay of a lost
//! answer, sends it again. And a draft with the very bytes of one sent before
//! the move, under the same id, passes for it.

use super::draft_update::{email_submitted, message_scope};
use super::held_send::Carrier;
use super::schedule_claim::{Listed, Scheduled, listed_status};
use super::{MailAccount, SubmissionAccount, to_acct_err};
use crate::core::id::{BlobId, ObjectState};
use crate::email::keyword::Keyword;
use crate::email::{DRAFT_KEYWORD, Email, EmailGet, EmailId, EmailSet, Property};
use crate::email_submission::{EmailSubmissionId, UndoStatus};
use crate::mailbox::MailboxId;
use crate::sync::error::is_state_mismatch;
use crate::sync::mail_set::{Guard, execute};
use bifrost_types::{AccountError, AccountOperation, FolderRole, UnsupportedReason};

/// The prefix of a draft's linkage keyword. Its suffix is the lowercase hex
/// SHA-256 of the native account id, a NUL and the draft's native id: RFC 8621
/// keywords are case-insensitive and servers return them lowercased, while ids
/// are case-sensitive, so they cannot be embedded as written. bifrost 0.2
/// hashed the draft's id alone ([`unbound_keyword`]).
const STAGING_KEYWORD_PREFIX: &str = "$bifrost-sent-for-";

/// The prefix of the keyword naming the draft the staging Email
/// replaced: the [`DraftCheck`], then the lowercase hex of
/// the draft's native id, which survives the case folding of keywords and can
/// be decoded again.
const SOURCE_KEYWORD_PREFIX: &str = "$bifrost-source-";

/// The prefix of the accepted marker ([`accepted_keyword`]).
const ACCEPTED_KEYWORD_PREFIX: &str = "$bifrost-accepted-";

/// The prefix of the placeholder ([`placeholder_keyword`]).
const PLACEHOLDER_KEYWORD_PREFIX: &str = "$bifrost-staged-";

/// Staging Emails one draft may have before the lookup fails closed. A
/// draft normally has none or one; more mean repeated crashes or refusals,
/// and a list the server truncated cannot prove absence.
const STAGING_QUERY_LIMIT: usize = 16;

/// The lowercase hex of the first `bytes` bytes of the SHA-256 of `parts`, a
/// NUL between them.
fn digest_hex(parts: &[&[u8]], bytes: usize) -> String {
    use sha2::Digest;
    use std::fmt::Write;
    let mut hasher = sha2::Sha256::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            hasher.update([0]);
        }
        hasher.update(part);
    }
    let mut hex = String::with_capacity(bytes * 2);
    for byte in &hasher.finalize()[..bytes] {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn marker(text: &str) -> Keyword {
    Keyword::parse(text).expect("a prefix and lowercase hex form a valid keyword")
}

/// The keyword linking every staging Email to the draft of `mail` it was made
/// from.
pub(super) fn staging_keyword(mail: &MailAccount, source: &EmailId) -> Keyword {
    let parts = [mail.id_str().as_bytes(), source.as_str().as_bytes()];
    marker(&format!(
        "{STAGING_KEYWORD_PREFIX}{}",
        digest_hex(&parts, 32)
    ))
}

/// The link as bifrost 0.2 wrote it, which does not name the account.
pub(super) fn unbound_keyword(source: &EmailId) -> Keyword {
    marker(&format!(
        "{STAGING_KEYWORD_PREFIX}{}",
        digest_hex(&[source.as_str().as_bytes()], 32)
    ))
}

/// 16 hex digits of the SHA-256 of a draft's message as it is stored: which
/// message a staging Email was made from, whatever ids are in use where it is
/// read (module doc).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DraftCheck(String);

impl DraftCheck {
    pub(super) fn of(raw: &[u8]) -> Self {
        Self(digest_hex(&[raw], 8))
    }

    /// Read the check of a keyword, which any client can have written.
    fn parse(text: &str) -> Option<Self> {
        hex16(text).then(|| Self(text.to_owned()))
    }
}

/// The keyword naming the draft of a staging Email, or
/// `None` when the id does not fit in a keyword (over 111 octets).
/// Without it no door could find a draft left beside its payload, so such a
/// draft goes out itself and keeps its stored Date, as a DKIM-signed one does.
pub(super) fn source_keyword(check: &DraftCheck, source: &EmailId) -> Option<Keyword> {
    use std::fmt::Write;
    let mut keyword = format!("{SOURCE_KEYWORD_PREFIX}{}-", check.0);
    for byte in source.as_str().bytes() {
        let _ = write!(keyword, "{byte:02x}");
    }
    Keyword::parse(&keyword).ok()
}

/// Whether [`source_keyword`] can name `source`.
pub(super) fn can_name(source: &EmailId) -> bool {
    source_keyword(&DraftCheck::of(b""), source).is_some()
}

/// The keyword saying that a submission of the staging Email of the draft with
/// `check` was accepted: `$bifrost-accepted-<check>[-<hint>]`, with the carrier
/// when it is named.
pub(super) fn accepted_keyword(check: &DraftCheck, carrier: &Carrier) -> Keyword {
    let mut text = format!("{ACCEPTED_KEYWORD_PREFIX}{}", check.0);
    if let Carrier::Named(hint) = carrier {
        text.push_str(&format!("-{hint}"));
    }
    marker(&text)
}

/// Imported for the accepted marker to replace, and until then what states the
/// check of a staging Email that does not name its draft.
pub(super) fn placeholder_keyword(check: &DraftCheck) -> Keyword {
    marker(&format!("{PLACEHOLDER_KEYWORD_PREFIX}{}", check.0))
}

/// The check and the carrier an accepted marker states.
fn parse_accepted(keyword: &Keyword) -> Option<(DraftCheck, Carrier)> {
    let text = keyword.as_str().strip_prefix(ACCEPTED_KEYWORD_PREFIX)?;
    let (check, carrier) = match text.split_once('-') {
        None => (text, Carrier::Accepted),
        Some((check, hint)) if hex16(hint) => (check, Carrier::Named(hint.to_owned())),
        Some(_) => return None,
    };
    Some((DraftCheck::parse(check)?, carrier))
}

fn hex16(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// What the keywords of a staging Email say about the draft it was made from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stated {
    /// Nothing: an Email of bifrost 0.2, or a stripped one.
    Nothing,
    Check(DraftCheck),
    /// Two different checks, or a marker nobody can read.
    Contradiction,
}

/// The check `links` state, in whichever markers they have.
fn stated(links: &[Keyword]) -> Stated {
    let mut found = Stated::Nothing;
    for link in links {
        let text = link.as_str();
        let check = if let Some(check) = text.strip_prefix(PLACEHOLDER_KEYWORD_PREFIX) {
            DraftCheck::parse(check)
        } else if let Some(name) = text.strip_prefix(SOURCE_KEYWORD_PREFIX) {
            name.split_once('-')
                .and_then(|(check, _)| DraftCheck::parse(check))
        } else if text.starts_with(ACCEPTED_KEYWORD_PREFIX) {
            parse_accepted(link).map(|(check, _)| check)
        } else {
            continue;
        };
        found = match (found, check) {
            (Stated::Nothing, Some(check)) => Stated::Check(check),
            (Stated::Check(one), Some(other)) if one == other => Stated::Check(one),
            _ => return Stated::Contradiction,
        };
    }
    found
}

/// The one accepted marker among `links`. Two that differ state none.
fn accepted_in(links: &[Keyword]) -> Option<(DraftCheck, Carrier)> {
    let mut stated = links.iter().filter_map(parse_accepted);
    match (stated.next(), stated.next()) {
        (Some(one), None) => Some(one),
        _ => None,
    }
}

/// The carrier a filed staging Email with these `links` states.
pub(super) fn filed_carrier(links: &[Keyword]) -> Carrier {
    accepted_in(links).map_or(Carrier::Unknown, |(_, carrier)| carrier)
}

/// The accepted marker of an Email with `links`, stating `carrier` and the
/// check the Email has. `None` for an Email that is no staging Email, or whose
/// markers state no one check.
pub(super) fn restated_marker(links: &[Keyword], carrier: &Carrier) -> Option<Keyword> {
    links
        .iter()
        .find(|link| link.as_str().starts_with(STAGING_KEYWORD_PREFIX))?;
    match stated(links) {
        Stated::Check(check) => Some(accepted_keyword(&check, carrier)),
        Stated::Nothing | Stated::Contradiction => None,
    }
}

/// Whether `link` is an accepted marker or its placeholder.
pub(super) fn is_acceptance(link: &Keyword) -> bool {
    link.as_str().starts_with(ACCEPTED_KEYWORD_PREFIX)
        || link.as_str().starts_with(PLACEHOLDER_KEYWORD_PREFIX)
}

/// [`stated`], for an Email found by a link to `draft`. A check counts only
/// beside the link that names the account: bifrost wrote no other pair in a
/// release, and builds in between hashed ids into the same markers.
fn stated_beside(mail: &MailAccount, links: &[Keyword], draft: &EmailId) -> Stated {
    if links.contains(&unbound_keyword(draft)) && !links.contains(&staging_keyword(mail, draft)) {
        return Stated::Nothing;
    }
    stated(links)
}

/// Whether an Email with `links` still is the staging Email of `draft` its
/// caller made, or took it for, with this `check`. One that lost its check since
/// is no other Email for it.
pub(super) fn stands_for(
    mail: &MailAccount,
    links: &[Keyword],
    draft: &EmailId,
    check: Option<&DraftCheck>,
) -> bool {
    let linked =
        links.contains(&staging_keyword(mail, draft)) || links.contains(&unbound_keyword(draft));
    linked
        && match (stated_beside(mail, links, draft), check) {
            (Stated::Check(now), Some(check)) => now == *check,
            (Stated::Nothing, _) => true,
            _ => false,
        }
}

/// The part of the submission's patch that records its acceptance on the
/// staging Email of the draft with `check` (module doc).
pub(super) fn accept(patch: &mut crate::email::EmailPatch, check: &DraftCheck) {
    patch
        .keyword(&placeholder_keyword(check), false)
        .keyword(&accepted_keyword(check, &Carrier::Accepted), true);
}

/// The hold of a send that declined its Sent copy.
pub(super) struct HeldImport<'a> {
    pub(super) message_id: &'a str,
    pub(super) drafts: &'a MailboxId,
}

/// The keywords the staging Email of `draft` is imported with: the draft's
/// own, so the Sent copy, or a payload a cancel returns to Drafts, has the
/// flags the user set, as a draft sent as stored has; `$seen`; and the
/// markers of this send, `link` first. `inherit` off leaves the draft's own
/// out, and `seen` off `$seen`, for a server that refused them
/// ([`refused_for_keywords`]). The markers are never left out: an unread copy
/// in Sent costs the user less than a message sent twice, or a draft lost to
/// a copy that cannot say what it was made from.
/// `source` is [`source_keyword`].
pub(super) fn import_keywords(
    draft: &Email,
    link: Keyword,
    check: &DraftCheck,
    inherit: bool,
    seen: bool,
    source: Keyword,
    held: Option<HeldImport<'_>>,
) -> Vec<Keyword> {
    let mut keywords = vec![link, placeholder_keyword(check)];
    if seen {
        keywords.push(Keyword::parse("$seen").expect("valid standard keyword"));
    }
    keywords.push(source);
    if let Some(held) = held {
        keywords.extend(super::held_send::hold_keywords(
            held.message_id,
            held.drafts,
        ));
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

/// Every keyword tying an Email to the staged send it carried. A payload
/// returned to Drafts loses them: it is an ordinary draft from then on.
pub(super) fn link_keywords(email: &Email) -> Vec<Keyword> {
    email
        .keywords()
        .into_iter()
        .filter(|keyword| {
            keyword.starts_with(STAGING_KEYWORD_PREFIX)
                || keyword.starts_with(SOURCE_KEYWORD_PREFIX)
                || keyword.starts_with(ACCEPTED_KEYWORD_PREFIX)
                || keyword.starts_with(PLACEHOLDER_KEYWORD_PREFIX)
        })
        .map(|keyword| Keyword::parse(keyword).expect("decoded Email keyword"))
        .collect()
}

/// The draft the Email of a schedule was sent in place of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Source {
    /// The Email is its own message: no staged send made it.
    Itself,
    /// The one with this id, if the message under it has this check.
    Draft(EmailId, DraftCheck),
    /// Linked to a draft its keywords do not name provably.
    Unproven,
}

/// Read the draft `links`, the keywords of `payload`, name. The name gives
/// authority over another Email, so it counts only when it is the single one,
/// is not the payload itself, reproduces the single linkage keyword, which
/// names the account, and no other marker states another check. Whether that
/// draft is the message found under the id is for whoever reads it to compare.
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
            .filter(|source| staging_keyword(mail, source) == **link)
            .and_then(|source| match stated(links) {
                Stated::Check(check) => Some((source, check)),
                _ => None,
            })
            .filter(|(source, check)| source_keyword(check, source).as_ref() == Some(*name))
            .map_or(Source::Unproven, |(source, check)| {
                Source::Draft(source, check)
            }),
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

/// A staging Email that names its draft can be restored even when
/// the submission's move to Sent failed.
pub(super) fn names_draft(links: &[Keyword]) -> bool {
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
/// Another message under the draft's id is not that draft, which is then not in
/// this account: nothing is left behind the payload.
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
    lost: &mut super::schedule_claim::Lost,
) -> Settled {
    use super::retire::{RetiredAt, retire_at};
    let (draft, check) = match source_of(mail, links, payload) {
        Source::Itself => return Settled::Clear,
        Source::Unproven => return Settled::Unproven,
        Source::Draft(draft, check) => (draft, check),
    };
    match retire_at(mail, &draft, &check, drafts, state, lost).await {
        RetiredAt::Already => Settled::Clear,
        RetiredAt::Moved => Settled::Moved,
        RetiredAt::Stays => Settled::Stays,
    }
}

/// A linked staging Email, read together with its draft.
struct Staged {
    seen: Scheduled,
    /// Imported so recently that its request may still submit it. An import
    /// and its submission travel in one request, so one older than
    /// [`IN_FLIGHT`] will never be submitted; its import stamped `receivedAt`.
    in_flight: bool,
    /// `receivedAt`, in seconds.
    received: Option<i64>,
    blob: Option<BlobId>,
    /// The Email under the id of its draft. `None`: there is none.
    source: Option<SourceRow>,
}

/// What the joint read says of the Email under the id of the draft.
struct SourceRow {
    /// Whether it is an editable draft at the state of the read.
    live: bool,
    blob: Option<BlobId>,
}

/// The message in `blob`, as it is stored.
pub(super) async fn stored_message(
    mail: &MailAccount,
    blob: Option<&BlobId>,
) -> Result<bytes::Bytes, crate::Error> {
    let blob = blob.ok_or(crate::Error::MissingResponseField("Email/get.blobId"))?;
    mail.client()
        .download(&crate::blob::BlobRef::new(mail.id().clone(), blob.clone()))
        .await
}

/// A draft whose staging Emails are judged, with its message once one of them
/// asked for it.
pub(super) struct Origin<'a> {
    id: &'a EmailId,
    message: Option<bytes::Bytes>,
}

impl<'a> Origin<'a> {
    pub(super) fn new(id: &'a EmailId) -> Self {
        Self { id, message: None }
    }

    /// The message never changes under one id, so it is read once.
    async fn message(
        &mut self,
        mail: &MailAccount,
        row: &SourceRow,
    ) -> Result<bytes::Bytes, crate::Error> {
        if let Some(message) = &self.message {
            return Ok(message.clone());
        }
        let message = stored_message(mail, row.blob.as_ref()).await?;
        Ok(self.message.insert(message).clone())
    }
}

/// Read a staging Email and its draft at one state. `None`: it is gone.
async fn read_staged(
    mail: &MailAccount,
    staging: &EmailId,
    source: &EmailId,
) -> Result<Option<Staged>, crate::Error> {
    let read = mail
        .call(
            EmailGet::new()
                .ids([staging.clone(), source.clone()])
                .properties(
                    super::held_send::hold_properties()
                        .into_iter()
                        .chain([Property::ReceivedAt]),
                ),
        )
        .await?;
    let email = match read.answer(staging, |email| email.id() == Some(staging)) {
        crate::core::answer::IdAnswer::NotFound(_) => return Ok(None),
        answer => answer.into_result(staging.as_str(), read.answer_context)?,
    };
    if !email.has_keywords() {
        return Err(crate::Error::MissingResponseField("Email/get.keywords"));
    }
    let received = email.received_at();
    let age = received.and_then(|imported| {
        jiff::Timestamp::now()
            .as_second()
            .checked_sub(imported)
            .and_then(|age| u64::try_from(age).ok())
    });
    let source = match read.answer(source, |email| email.id() == Some(source)) {
        crate::core::answer::IdAnswer::NotFound(_) => None,
        // One that cannot be read is not one that is gone.
        answer => {
            let source = answer.into_result(source.as_str(), read.answer_context)?;
            Some(SourceRow {
                live: source.keywords().contains(&DRAFT_KEYWORD)
                    && !super::retire::is_consumed(source)
                    && !super::retire::backs_schedule(source),
                blob: source.blob_id().cloned(),
            })
        }
    };
    Ok(Some(Staged {
        seen: Scheduled::of(email, staging, read.state().clone()),
        received,
        blob: email.blob_id().cloned(),
        source,
        // An unreadable or future import time proves nothing has ended.
        in_flight: age.is_none_or(|age| age < IN_FLIGHT.as_secs()),
    }))
}

/// What became of the send a staging Email was imported for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Fate {
    /// A pending or final submission names it.
    Live(EmailSubmissionId),
    /// It is under a claim, or the answers contradict each other: ask again.
    Unsettled,
    /// Its own carrier was canceled.
    Withdrawn,
    /// It was accepted for sending, and the server no longer lists the
    /// submission that carried it. As far as anyone can tell it went out.
    Accepted,
    /// A canceled submission names it, and nothing says whether that is the
    /// one that carried the message.
    Untold,
    /// Its keywords contradict each other about the draft it was made from, or
    /// they state none, a submission names it or a claim is on it, and its
    /// message is not that of the draft. It may be a copy of another draft's
    /// send.
    Unproven,
    /// Nothing shows that it was ever submitted, or the user made it a draft.
    Unsubmitted,
}

/// A staging Email and what became of its send.
pub(super) struct Judged {
    staged: Staged,
    pub(super) fate: Fate,
    /// The check of its draft it states.
    pub(super) check: Option<DraftCheck>,
}

impl Judged {
    pub(super) fn id(&self) -> &EmailId {
        &self.staged.seen.id
    }

    /// Whether settling it can write, rather than only refuse the door.
    fn writes(&self) -> bool {
        matches!(self.fate, Fate::Withdrawn | Fate::Unsubmitted)
    }
}

/// Judge the staging Email `staging` found by the link of `origin`. It is read
/// before its submissions, so a submission or a claim that comes later moves a
/// state the door still guards its own write by. `None`: it is gone, or it was
/// made from another message than the one under that id (module doc), and then
/// nothing about it, a submission or a claim included, concerns the draft.
///
/// Without a draft there is nothing to compare, nor to lose: the link alone
/// says that this was its send. A hold keeps its meaning under a `$draft` some
/// writer added, as every other door has it.
pub(super) async fn judge(
    mail: &MailAccount,
    submission: &SubmissionAccount,
    staging: &EmailId,
    origin: &mut Origin<'_>,
) -> Result<Option<Judged>, crate::Error> {
    let Some(staged) = read_staged(mail, staging, origin.id).await? else {
        return Ok(None);
    };
    let seen = &staged.seen;
    let said = stated_beside(mail, &seen.links, origin.id);
    if let (Stated::Check(check), Some(row)) = (&said, &staged.source)
        && DraftCheck::of(&origin.message(mail, row).await?) != *check
    {
        return Ok(None);
    }
    let live = super::draft_update::submission_naming(submission, staging).await?;
    // A claim is only ever put on an Email a pending submission named, so it
    // is as much evidence of a send as a listed submission. The message can
    // differ because the server repaired the import. Passing the Email over
    // would then send the draft beside the replacement of a reschedule.
    let unproven = match (&said, &staged.source) {
        (Stated::Contradiction, _) => true,
        (Stated::Nothing, Some(row)) if live.is_some() || !seen.is_free() => !restamps(
            &origin.message(mail, row).await?,
            &stored_message(mail, staged.blob.as_ref()).await?,
        ),
        _ => false,
    };
    let marked = said != Stated::Nothing && accepted_in(&seen.links).is_some();
    let named = matches!(source_of(mail, &seen.links, staging), Source::Draft(..));
    let fate = if unproven {
        Fate::Unproven
    } else if let Some(live) = live {
        Fate::Live(live)
    } else if !seen.is_free() {
        Fate::Unsettled
    } else if seen.draft && !seen.carries_hold {
        Fate::Unsubmitted
    } else {
        match &seen.carrier {
            Carrier::Named(hint) if marked || seen.carries_hold => {
                match listed_status(submission, staging, hint).await? {
                    Listed::Row(Some(UndoStatus::Canceled)) => Fate::Withdrawn,
                    Listed::Absent if marked || named => Fate::Accepted,
                    Listed::Absent => Fate::Unsubmitted,
                    Listed::Row(_) | Listed::Unclear => Fate::Unsettled,
                }
            }
            _ if super::held_send::named_by(submission, staging, UndoStatus::Canceled).await? => {
                Fate::Untold
            }
            carrier if marked || (named && *carrier == Carrier::Accepted) => Fate::Accepted,
            _ => Fate::Unsubmitted,
        }
    };
    // A door may remove it as a leftover of the draft, so it has to be one.
    let removable = match fate {
        Fate::Unsubmitted => !seen.draft && !staged.in_flight,
        Fate::Withdrawn => true,
        _ => false,
    };
    if removable
        && said == Stated::Nothing
        && let Some(row) = &staged.source
        && !restamps(
            &origin.message(mail, row).await?,
            &stored_message(mail, staged.blob.as_ref()).await?,
        )
    {
        return Ok(None);
    }
    Ok(Some(Judged {
        staged,
        fate,
        check: match said {
            Stated::Check(check) => Some(check),
            Stated::Nothing | Stated::Contradiction => None,
        },
    }))
}

/// Whether `staging` is `draft` but for the two fields [`restamped`] replaces.
fn restamps(draft: &[u8], staging: &[u8]) -> bool {
    let rest = |raw| super::draft_edit::splice_headers(raw, &RESTAMPED, &[]);
    matches!((rest(draft), rest(staging)), (Ok(draft), Ok(staging)) if draft == staging)
}

/// Judge every staging Email of `source`, the newest first. Where the draft is
/// gone and an old copy is linked to its id beside its own send, that is the
/// likelier one of the two.
pub(super) async fn judge_all(
    mail: &MailAccount,
    submission: &SubmissionAccount,
    source: &EmailId,
) -> Result<Vec<Judged>, crate::Error> {
    let mut origin = Origin::new(source);
    let mut judged = Vec::new();
    for staging in linked_stagings(mail, source).await? {
        judged.extend(judge(mail, submission, &staging, &mut origin).await?);
    }
    judged.sort_by(|one, other| {
        let key = |judged: &Judged| (judged.staged.received, judged.id().as_str().to_owned());
        key(other).cmp(&key(one))
    });
    Ok(judged)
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

/// Whether `payload` is all that is left of the draft it was sent in place
/// of: that draft no longer exists, though another message may have its id,
/// nor does another staging Email linked to that id. No
/// send of it can then be running, since one either imports a staging Email
/// or submits the draft itself. A draft kept for another mailbox proves
/// nothing: a send that read it before it was retired can still submit it.
pub(super) async fn sole_copy(
    mail: &MailAccount,
    links: &[Keyword],
    payload: &EmailId,
) -> Result<bool, crate::Error> {
    let Source::Draft(draft, check) = source_of(mail, links, payload) else {
        return Ok(false);
    };
    let Some(seen) = read_staged(mail, payload, &draft).await? else {
        return Ok(false);
    };
    if let Some(row) = &seen.source
        && DraftCheck::of(&stored_message(mail, row.blob.as_ref()).await?) == check
    {
        return Ok(false);
    }
    Ok(linked_stagings(mail, &draft)
        .await?
        .iter()
        .all(|other| other == payload))
}

/// Every Email linked to the draft, in the form of bifrost 0.2 too, other than
/// the draft.
/// Fails closed unless the answer is the complete first page: a capped or
/// offset page cannot prove that no other staging Email exists.
pub(super) async fn linked_stagings(
    mail: &MailAccount,
    source: &EmailId,
) -> Result<Vec<EmailId>, crate::Error> {
    let found = mail
        .call(
            crate::email::EmailQuery::new()
                .filter(crate::core::query::Filter::or(
                    [staging_keyword(mail, source), unbound_keyword(source)].map(|link| {
                        crate::core::query::Filter::from(crate::email::query::Filter::has_keyword(
                            link,
                        ))
                    }),
                ))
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

/// The fields a restamp replaces.
const RESTAMPED: [&str; 2] = ["Date", "Message-ID"];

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
    super::draft_edit::splice_headers(raw, &RESTAMPED, &fields)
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
/// staging Email linked to it ([`settle_all`]). A staging Email imported or
/// removed after the door read the draft moved the Email state, so the door's
/// own guarded write fails rather than slipping past it.
pub(super) async fn settle_stagings(
    mail: &MailAccount,
    submission: Option<&SubmissionAccount>,
    source: &EmailId,
    op: AccountOperation,
) -> Result<(), AccountError> {
    let Some(submission) = submission else {
        return Ok(());
    };
    let judged = judge_all(mail, submission, source)
        .await
        .map_err(unwritten(op))?;
    settle_all(mail, submission, judged, source, op).await
}

/// Settle the staging Emails of the draft `source` for a door about to send,
/// edit or discard it. Those that can only refuse the door come first, so
/// nothing is written for a door another one stops.
pub(super) async fn settle_all(
    mail: &MailAccount,
    submission: &SubmissionAccount,
    mut judged: Vec<Judged>,
    source: &EmailId,
    op: AccountOperation,
) -> Result<(), AccountError> {
    judged.sort_by_key(Judged::writes);
    for judged in judged {
        settle(mail, submission, judged, source, op).await?;
    }
    Ok(())
}

/// The error of a read made before any write: retrying it cannot send or
/// save anything.
fn unwritten(op: AccountOperation) -> impl Fn(crate::Error) -> AccountError {
    move |error| {
        to_acct_err(op)(error)
            .into_builder()
            .idempotency_override(true)
            .try_build()
            .expect("valid staging read error")
    }
}

/// Reads and guarded removals of one staging Email before the door gives up.
const SETTLE_ATTEMPTS: u32 = 3;

/// Settle one staging Email for a door about to send, edit or discard the
/// draft `source`:
///
/// - Sent, or accepted as far as anyone can tell: `draft_update` refuses (an
///   Outlook user does not edit a message that was sent), and `draft_discard`
///   goes on, since the draft is the leftover of that send. `draft_send`
///   completes such a send before it comes here.
/// - Under a claim, the door is refused with a retryable conflict.
/// - Canceled, and not known whether that was all: a send or an edit is refused
///   for good, so no outbox repeats it. The user looks, and takes the staging
///   Email back (`schedule_claim::abandon`) or deletes it. A discard goes on.
/// - Not provably made from this draft, a send or an edit is refused for good
///   too. An Outlook user can look whether the message went out, and cannot
///   get back a draft that was removed for another one's send.
/// - Withdrawn, whatever its age, it is removed when Drafts alone contains it.
///   Elsewhere a held one refuses the door: the queue sweep would return it
///   beside what the door made of the draft. A filed one is let go
///   ([`Scheduled::detach`]).
/// - With nothing to show that it was ever submitted, `draft_send` ignores
///   it: its own submission is guarded by a state read before this one. The
///   other doors are refused while its request may still submit it (an edit
///   saved now must not be followed by the old text going out), and then
///   remove it when Drafts alone contains it. The user's own stays.
///
/// A removal is guarded by the one state at which the staging Email, its
/// draft and the absence of a live submission were read, and a moved state
/// reads all of them again: what made it safe is that the draft was still
/// there.
async fn settle(
    mail: &MailAccount,
    submission: &SubmissionAccount,
    mut judged: Judged,
    source: &EmailId,
    op: AccountOperation,
) -> Result<(), AccountError> {
    let mut drafts: Option<Option<MailboxId>> = None;
    let staging = judged.id().clone();
    let mut origin = Origin::new(source);
    let refused = |detail| {
        Err(crate::sync::error::unsupported_error(
            op,
            Some(message_scope(mail, source)),
            UnsupportedReason::RequestShape,
            detail,
        ))
    };
    for _ in 0..SETTLE_ATTEMPTS {
        let Staged {
            seen,
            in_flight,
            source: row,
            ..
        } = &judged.staged;
        let withdrawn = match judged.fate {
            Fate::Live(_) | Fate::Accepted | Fate::Untold | Fate::Unproven
                if op == AccountOperation::DraftDiscard =>
            {
                return Ok(());
            }
            // Only since it was judged: the next call completes that send.
            Fate::Live(_) | Fate::Accepted if op == AccountOperation::DraftSend => {
                return Err(unsettled(op));
            }
            Fate::Live(_) | Fate::Accepted => {
                return refused("the message was already sent from this draft");
            }
            Fate::Unsettled => return Err(unsettled(op)),
            Fate::Untold => {
                return refused(
                    "an earlier send of this draft was accepted and a cancel of it is listed, but \
                     not whether the message went out; look for its copy in Sent or Drafts",
                );
            }
            Fate::Unproven => {
                return refused(
                    "a message is linked to this draft as its earlier send, but is not provably \
                     made from it; look in Sent whether this message went out",
                );
            }
            Fate::Withdrawn => true,
            Fate::Unsubmitted => false,
        };
        if !withdrawn {
            if op == AccountOperation::DraftSend {
                return Ok(());
            }
            if *in_flight {
                return Err(unsettled(op));
            }
        }
        let drafts = match &drafts {
            Some(drafts) => drafts,
            None => drafts.insert(
                super::containers::role_mailboxes(mail, &[FolderRole::Drafts], op)
                    .await?
                    .remove(&FolderRole::Drafts),
            ),
        };
        let guarded = !seen.state.as_str().is_empty() && row.as_ref().is_some_and(|row| row.live);
        let removable = guarded
            && !seen.draft
            && (!withdrawn || !seen.carries_hold || seen.hold.is_some())
            && drafts.as_ref().is_some_and(|drafts| seen.only_in(drafts));
        if !removable && !withdrawn {
            return Ok(());
        }
        if !removable && seen.carries_hold {
            return Err(unsettled(op));
        }
        // A draft that is none any more is the door's own check to refuse.
        if !guarded {
            return Ok(());
        }
        if email_submitted(submission, &staging)
            .await
            .map_err(unwritten(op))?
        {
            return Err(unsettled(op));
        }
        let settled = if removable {
            async {
                execute(mail, Guard::Exact(&seen.state), || {
                    Ok(EmailSet::new().destroy([staging.clone()]))
                })
                .await?
                .destroyed(&staging)
            }
            .await
        } else {
            seen.write(mail, |patch| seen.detach(patch)).await
        };
        match settled {
            Ok(()) => return Ok(()),
            Err(error) if is_state_mismatch(&error) => {}
            Err(_) => return Err(unsettled(op)),
        }
        match judge(mail, submission, &staging, &mut origin)
            .await
            .map_err(unwritten(op))?
        {
            Some(now) => judged = now,
            None => return Ok(()),
        }
    }
    Err(unsettled(op))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_that_cannot_be_read_or_agree_proves_no_draft() {
        let (one, other) = (DraftCheck::of(b"one"), DraftCheck::of(b"other"));
        let link = unbound_keyword(&EmailId::new("abc"));
        // What bifrost 0.2 left on the server: the SHA-256 of the id.
        assert_eq!(
            link.as_str(),
            "$bifrost-sent-for-ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let carrier = Carrier::Accepted;
        let name = source_keyword(&one, &EmailId::new("abc")).unwrap();
        for (links, said) in [
            (vec![link.clone()], Stated::Nothing),
            (vec![link.clone(), name.clone()], Stated::Check(one.clone())),
            (
                vec![name.clone(), accepted_keyword(&one, &carrier)],
                Stated::Check(one.clone()),
            ),
            (
                vec![name, accepted_keyword(&other, &carrier)],
                Stated::Contradiction,
            ),
            (
                vec![placeholder_keyword(&one), placeholder_keyword(&other)],
                Stated::Contradiction,
            ),
            (
                vec![marker(&format!("{ACCEPTED_KEYWORD_PREFIX}someone"))],
                Stated::Contradiction,
            ),
        ] {
            assert_eq!(stated(&links), said, "{links:?}");
        }
        for keyword in [link, placeholder_keyword(&one)] {
            assert_eq!(keyword.as_str(), keyword.as_str().to_ascii_lowercase());
        }
    }

    /// Only the two fields a restamp replaces may differ, and header line
    /// endings, which it writes anew.
    #[test]
    fn a_restamped_message_is_recognized_and_another_is_not() {
        let raw =
            b"From: a@example.test\nDate: Mon, 1 Jan 2001 00:00:00 +0000\nSubject: hi\n\nbody\n";
        let at = jiff::Timestamp::from_second(1_700_000_000).unwrap();
        let sent = restamped(raw, at, "new@example.test").unwrap().unwrap();
        assert!(restamps(raw, &sent));
        for (from, to) in [("hi", "ho"), ("body", "text")] {
            let other = String::from_utf8(sent.clone()).unwrap().replace(from, to);
            assert!(!restamps(raw, other.as_bytes()), "{to}");
        }
        assert!(!restamps(b"", b""), "nothing is read from no message");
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
