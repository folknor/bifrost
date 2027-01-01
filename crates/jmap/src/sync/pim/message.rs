//! Message and thread hydration and shared message projection.

use super::body::address_from_jmap;
use super::{to_acct_err, unix_to_system_time};
use crate::email::{
    BodyProperty, Email, EmailBodyPart, EmailGet, EmailId, Property as EmailProperty,
};
use crate::thread::{ThreadGet, ThreadId as JmapThreadId};
use bifrost_types::{
    AccountError, AccountFuture, AccountOperation, AttachmentPart, AttachmentSource,
    BlobCapabilities, BlobEncoding, BlobHandle, BlobId, BodyPart, DraftPart, HydrationProjection,
    Importance, MailboxId, MembershipScope, Message, MessageAttachment, ObjectId, ThreadHydration,
    ThreadId, attachment_file_name,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub(crate) fn thread_hydrate(
    foreign_mail: Arc<crate::sync::registry::Registry>,
    thread: ThreadId,
) -> AccountFuture<Result<ThreadHydration, AccountError>> {
    Box::pin(async move {
        let Some(mail) = foreign_mail.object(&thread.0).cloned() else {
            return Err(crate::sync::error::no_route(
                AccountOperation::HydrateThread,
                bifrost_types::ResourceKind::Thread,
                &thread.0,
                bifrost_types::ErrorScope::Thread { id: thread.clone() },
            ));
        };
        let jmap_thread_id = JmapThreadId::new(mail.wire(&thread.0).to_owned());
        let thread_response = mail
            .call(ThreadGet::new().ids([jmap_thread_id.clone()]).properties([
                crate::thread::Property::Id,
                crate::thread::Property::EmailIds,
            ]))
            .await
            .map_err(to_acct_err(AccountOperation::HydrateThread))?;
        let scope = bifrost_types::ErrorScope::Thread {
            id: (thread.0.clone()).into(),
        };
        let answer_error = || {
            crate::sync::error::scoped_answer_error(AccountOperation::HydrateThread, scope.clone())
        };
        // Correlate the row to the requested thread: an unrelated row would
        // show another conversation under this one's id.
        let thread_object = thread_response
            .answer(&jmap_thread_id, |row| row.id() == &jmap_thread_id)
            .into_result(&thread.0, thread_response.answer_context)
            .map_err(answer_error())?;
        // A thread listing one member twice is still one message.
        let mut seen = std::collections::HashSet::new();
        let order = thread_object
            .email_ids()
            .ok_or_else(|| {
                to_acct_err(AccountOperation::HydrateThread)(crate::Error::MissingResponseField(
                    "Thread/get.emailIds",
                ))
            })?
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .cloned()
            .collect::<Vec<_>>();
        if order.is_empty() {
            return Ok(ThreadHydration {
                id: thread,
                messages: Vec::new(),
            });
        }
        let response = mail
            .call(
                EmailGet::new()
                    .ids(order.clone())
                    .properties(message_properties(HydrationProjection::Full))
                    .fetch_text_body_values(true)
                    .fetch_html_body_values(true)
                    .body_properties(body_properties()),
            )
            .await
            .map_err(to_acct_err(AccountOperation::HydrateThread))?;
        let answer_context = response.answer_context;
        let not_found = response
            .not_found()
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        // Index the rows by id, noting an id carried by more than one row
        // (the requested order is already deduplicated, so each row moves
        // out once and no body is cloned).
        let mut by_id = HashMap::new();
        for email in response.into_list() {
            if let Some(id) = email.id().cloned() {
                by_id
                    .entry(id)
                    .and_modify(|(_, repeated)| *repeated = true)
                    .or_insert((email, false));
            }
        }
        let mut messages = Vec::new();
        for id in order {
            let (email, repeated) = by_id
                .remove(&id)
                .map_or((None, false), |(email, repeated)| (Some(email), repeated));
            // A member declared gone was deleted between the two reads and
            // is simply no longer in the conversation. A member the server
            // left unanswered, or answered with two rows, has no per-member
            // failure lane in a `ThreadHydration`: fail the whole read
            // (retryable) rather than show the conversation with a message
            // silently missing.
            let email = match crate::core::answer::IdAnswer::from_observed(
                email,
                repeated,
                None,
                not_found.contains(&id),
            ) {
                crate::core::answer::IdAnswer::NotFound(_) => continue,
                answer => answer
                    .into_result(id.as_str(), answer_context)
                    .map_err(answer_error())?,
            };
            let mut message = email_to_message(email, HydrationProjection::Full);
            // The member ids came off the wire in the owning account's own
            // namespace. Handed back unqualified they would route no
            // follow-on request (blob download, container join, a
            // per-message mutation), so qualify them into the same
            // namespace inventory and `message_hydrate` mint.
            qualify_message_ids(
                &mut message.id,
                message.thread_id.as_mut(),
                &mut message.memberships,
                &mut message.attachments,
                &mail,
            );
            qualify_draft_parts(&mut message.draft_parts, &message.id, &mail);
            messages.push(message);
        }
        // The hydration's own id is the id the CALLER submitted, verbatim,
        // so a round-trip through this door is byte-stable.
        Ok(ThreadHydration {
            id: thread,
            messages,
        })
    })
}

/// Qualify a `Message`'s ids with the account that returned it.
///
/// `email_to_message` reads the native ids off the wire, but every id a
/// consumer hands back to this crate (`open_blob`, `get_stream`, a container
/// join against `containers_list`) has to be self-routing. Without this the
/// hydrated message's own id, its container ids, and its attachment blob ids
/// name no account, so no follow-up request can be routed and the container
/// ids join nothing.
///
/// The `thread_id` is qualified for the same reason, and it is the
/// sharpest one: the consumer hands it back as `thread_hydrate(thread)`
/// and as `MutationTarget::Thread`, each of which expands it through an
/// accountId-scoped `Thread/get`. A thread id that does not name its
/// account could, on an id collision, land a write on an unrelated
/// thread's messages.
///
/// Pure over the message fields so the qualification is unit-pinnable
/// without constructing a whole `Message`.
pub(super) fn qualify_message_ids(
    id: &mut ObjectId,
    thread_id: Option<&mut ThreadId>,
    memberships: &mut Vec<MembershipScope>,
    attachments: &mut [MessageAttachment],
    mail: &super::MailAccount,
) {
    let account = mail.id_str();
    id.0 = crate::sync::foreign::encode_object(account, &id.0);
    if let Some(thread) = thread_id {
        thread.0 = crate::sync::foreign::encode_object(account, &thread.0);
    }
    // Use inventory's qualifier so typed reads retain the same folder
    // namespace and owner annotation as bulk metadata reads.
    crate::sync::inventory::qualify_memberships(memberships, account, mail.is_shared());
    for attachment in attachments {
        if let AttachmentSource::Blob(blob) = &mut attachment.source {
            blob.id = BlobId(crate::sync::foreign::encode_object(account, &blob.id.0));
        }
    }
}

pub(crate) fn message_hydrate(
    foreign_mail: Arc<crate::sync::registry::Registry>,
    message: ObjectId,
    projection: HydrationProjection,
) -> AccountFuture<Result<Message, AccountError>> {
    Box::pin(async move {
        // `Email/get` is accountId-scoped. A foreign-qualified id therefore
        // has to run against its OWNING account's handle: on the primary
        // handle it either 404s (reporting the encoded id verbatim, which is
        // how this surfaced downstream) or resolves an unrelated primary
        // object that happens to share the native id. `get_stream` already
        // routed per id; this one-id door did not, and it is the door the
        // engine's `message_hydrate` passthrough funnels into.
        let Some(mail) = foreign_mail.object(&message.0).cloned() else {
            return Err(crate::sync::error::no_route(
                AccountOperation::HydrateMessage,
                bifrost_types::ResourceKind::Message,
                &message.0,
                bifrost_types::ErrorScope::Message {
                    id: message.clone(),
                },
            ));
        };
        let wire_id = EmailId::new(mail.wire(&message.0).to_owned());
        let get = message_request(wire_id.clone(), projection);
        let response = mail
            .call(get)
            .await
            .map_err(to_acct_err(AccountOperation::HydrateMessage))?;
        // Correlate the row to the requested id: an unrelated row would be
        // shown as this message.
        let matches = |email: &Email| email.id() == Some(&wire_id);
        response
            .answer(&wire_id, matches)
            .into_result(&message.0, response.answer_context)
            .map_err(crate::sync::error::scoped_answer_error(
                AccountOperation::HydrateMessage,
                bifrost_types::ErrorScope::Message {
                    id: (message.0.clone()).into(),
                },
            ))?;
        // Exactly one row matches, established just above.
        let Some(email) = response.into_list().into_iter().find(matches) else {
            return Err(crate::sync::error::internal_invariant(
                AccountOperation::HydrateMessage,
                "the correlated Email/get row vanished",
            ));
        };
        let mut hydrated = email_to_message(email, projection);
        qualify_message_ids(
            &mut hydrated.id,
            hydrated.thread_id.as_mut(),
            &mut hydrated.memberships,
            &mut hydrated.attachments,
            &mail,
        );
        qualify_draft_parts(&mut hydrated.draft_parts, &hydrated.id, &mail);
        Ok(hydrated)
    })
}

fn message_request(id: EmailId, projection: HydrationProjection) -> EmailGet {
    let get = EmailGet::new()
        .ids([id])
        .properties(message_properties(projection));
    let with_values = |get: EmailGet| {
        get.fetch_text_body_values(true)
            .fetch_html_body_values(true)
            .body_properties(body_properties())
    };
    match projection {
        // On the wire, a limit of zero means none.
        HydrationProjection::Preview(0) => get.body_properties(body_properties()),
        HydrationProjection::Preview(limit) => {
            with_values(get).max_body_value_bytes(limit.max(PREVIEW_VALUE_BYTES))
        }
        HydrationProjection::Full | HydrationProjection::FullWithBlobs => with_values(get),
        _ => get,
    }
}

/// What a preview asks for of each body value at least. An HTML mail can start
/// with a long style sheet.
const PREVIEW_VALUE_BYTES: usize = 64 * 1024;

fn message_properties(projection: HydrationProjection) -> Vec<EmailProperty> {
    let mut properties = vec![
        EmailProperty::Id,
        EmailProperty::ThreadId,
        EmailProperty::MailboxIds,
        EmailProperty::Keywords,
        EmailProperty::From,
        EmailProperty::To,
        EmailProperty::Cc,
        EmailProperty::Bcc,
        EmailProperty::ReplyTo,
        EmailProperty::Subject,
        EmailProperty::SentAt,
        EmailProperty::ReceivedAt,
        EmailProperty::Size,
        EmailProperty::InReplyTo,
        EmailProperty::References,
        EmailProperty::BlobId,
    ];
    if matches!(
        projection,
        HydrationProjection::Preview(_)
            | HydrationProjection::Full
            | HydrationProjection::FullWithBlobs
    ) {
        properties.extend([
            EmailProperty::Preview,
            EmailProperty::TextBody,
            EmailProperty::HtmlBody,
            EmailProperty::BodyValues,
            EmailProperty::Attachments,
        ]);
    }
    if matches!(
        projection,
        HydrationProjection::Full | HydrationProjection::FullWithBlobs
    ) {
        // The tree a draft's editor reads, from the same snapshot as the
        // rest of the message: `draft_parts` is built from it alone.
        properties.push(EmailProperty::BodyStructure);
    }
    properties
}

/// The body-part properties hydration asks for. A superset of what the draft
/// editor reads (`draft_update`'s stored read), so `draft_parts` comes from
/// a tree the editor would classify and witness identically.
pub(super) fn body_properties() -> Vec<BodyProperty> {
    vec![
        BodyProperty::PartId,
        BodyProperty::BlobId,
        BodyProperty::Size,
        BodyProperty::Name,
        BodyProperty::Type,
        BodyProperty::Cid,
        BodyProperty::Disposition,
        BodyProperty::Location,
        BodyProperty::Headers,
        BodyProperty::SubParts,
    ]
}

/// The stored parts `draft_update` can remove from `email`, each with a
/// reference bound to `email`'s wire id (qualified later by
/// [`qualify_draft_parts`]). Empty unless the Email is a draft whose tree
/// the editor accepts: a reference is handed out exactly where the writer
/// would honour it at this read.
fn draft_parts(email: &Email) -> Vec<DraftPart> {
    if !email.keywords().contains(&crate::email::DRAFT_KEYWORD) {
        return Vec::new();
    }
    let (Some(id), Some(root)) = (email.id(), email.body_structure()) else {
        return Vec::new();
    };
    let Ok(parts) = super::draft_edit::editable_occurrences(root) else {
        return Vec::new();
    };
    parts
        .into_iter()
        .filter_map(|part| {
            let (blob, headers) = super::draft_edit::witness(part)?;
            let reference = AttachmentPart::new(
                ObjectId(id.to_string()),
                part.part_id()?.to_string(),
                blob,
                headers,
            );
            let mut draft_part = DraftPart::new(reference, attachment_source(part)?);
            draft_part.filename = part.name().and_then(attachment_file_name);
            draft_part.content_type = part.content_type().map(str::to_string);
            draft_part.content_id = part.content_id().map(super::draft_edit::bare_cid);
            draft_part.content_location = part.content_location().map(str::to_string);
            draft_part.size = part.size();
            Some(draft_part)
        })
        .collect()
}

/// Qualify the references and blob sources of `draft_parts` the way
/// [`qualify_message_ids`] qualified the message: `id` is the message's
/// already-qualified id.
pub(super) fn qualify_draft_parts(
    draft_parts: &mut [DraftPart],
    id: &ObjectId,
    mail: &super::MailAccount,
) {
    let account = mail.id_str();
    for part in draft_parts {
        part.part.set_message(id.clone());
        if let AttachmentSource::Blob(blob) = &mut part.source {
            blob.id = BlobId(crate::sync::foreign::encode_object(account, &blob.id.0));
        }
    }
}

fn email_to_message(email: Email, projection: HydrationProjection) -> Message {
    let id = ObjectId(email.id().map(ToString::to_string).unwrap_or_default());
    // Match search so a lone result opens without a thread, even after
    // the caller qualifies the message for its owning account.
    let thread_id = email
        .thread_id()
        .filter(|id| !id.as_str().is_empty())
        .map(|id| ThreadId(id.to_string()));
    let memberships = email
        .mailbox_ids()
        .into_iter()
        .map(|id| MembershipScope::Mailbox(MailboxId(id.to_string())))
        .collect();
    // Bifrost's reserved markers are not user flags.
    let flags = crate::sync::mail_set::public_keywords(&email)
        .into_iter()
        .map(str::to_string)
        .collect::<bifrost_types::FlagSet>();
    let mut incomplete = false;
    let (body_text, body_html) = match projection {
        HydrationProjection::Preview(limit) => (preview(&email, limit), None),
        HydrationProjection::Full | HydrationProjection::FullWithBlobs => (
            plain_body(&email, &mut incomplete),
            rich_body(&email, &mut incomplete),
        ),
        _ => (None, None),
    };
    let mut attachments: Vec<_> = email.attachments().unwrap_or_default().iter().collect();
    if matches!(
        projection,
        HydrationProjection::Full | HydrationProjection::FullWithBlobs
    ) {
        add_unlisted_files(&email, &mut attachments);
    }

    Message {
        id,
        thread_id,
        from: email
            .from()
            .unwrap_or_default()
            .iter()
            .map(address_from_jmap)
            .collect(),
        to: email
            .to()
            .unwrap_or_default()
            .iter()
            .map(address_from_jmap)
            .collect(),
        cc: email
            .cc()
            .unwrap_or_default()
            .iter()
            .map(address_from_jmap)
            .collect(),
        bcc: email
            .bcc()
            .unwrap_or_default()
            .iter()
            .map(address_from_jmap)
            .collect(),
        reply_to: email
            .reply_to()
            .unwrap_or_default()
            .iter()
            .map(address_from_jmap)
            .collect(),
        subject: email.subject().map(str::to_string),
        date: email
            .sent_at()
            .or_else(|| email.received_at())
            .and_then(unix_to_system_time),
        memberships,
        importance: if flags.contains("$important") {
            Importance::High
        } else {
            Importance::Normal
        },
        flags,
        body_text,
        body_html,
        attachments: attachments
            .into_iter()
            .filter_map(attachment_from_part)
            .collect(),
        draft_parts: if matches!(
            projection,
            HydrationProjection::Full | HydrationProjection::FullWithBlobs
        ) {
            draft_parts(&email)
        } else {
            Vec::new()
        },
        size_bytes: email.size(),
        in_reply_to: email.in_reply_to().and_then(|ids| ids.first().cloned()),
        // The server's parsed spelling is kept, but an entry the shared
        // References rule would refuse (one too long to write back, say) is
        // dropped, so a reopened draft's list always saves again.
        references: email
            .references()
            .unwrap_or_default()
            .iter()
            .filter(|id| bifrost_types::message_id::reference_entry_fault(id).is_none())
            .cloned()
            .collect(),
        incomplete,
    }
}

/// Whether a body part is plain text or HTML, `None` for anything else.
/// RFC 8621 section 4.1.4 lets both body lists hold inline media, and plain
/// text or HTML in either list where the message has no version in the other
/// form.
fn is_html(part: &EmailBodyPart) -> Option<bool> {
    let media_type = part.content_type().unwrap_or("text/plain");
    if media_type.eq_ignore_ascii_case("text/html") {
        Some(true)
    } else {
        media_type
            .eq_ignore_ascii_case("text/plain")
            .then_some(false)
    }
}

/// The text of a body part. Marks the message incomplete if some is missing.
fn body_value<'a>(email: &'a Email, part: &EmailBodyPart, incomplete: &mut bool) -> &'a str {
    match part.part_id().and_then(|id| email.body_value(id)) {
        Some(value) => {
            *incomplete |= value.is_truncated() || value.is_encoding_problem();
            value.value()
        }
        None => {
            *incomplete = true;
            ""
        }
    }
}

/// `Message::body_text`: all of the message, or `None` if some of it is HTML
/// only. The part types decide before any value is read, so that a missing
/// value cannot pass a part of the message off as all of it.
fn plain_body(email: &Email, incomplete: &mut bool) -> Option<String> {
    let mut parts = Vec::new();
    for part in email.text_body().unwrap_or_default() {
        match is_html(part) {
            Some(true) => return None,
            Some(false) => parts.push(part),
            None => {}
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut whole = String::new();
    for part in parts {
        if !whole.is_empty() && !whole.ends_with('\n') {
            whole.push('\n');
        }
        whole.push_str(body_value(email, part, incomplete));
    }
    Some(whole)
}

/// The start of the message, at most `limit` bytes, for a list of messages.
/// `None` if the server names no text and has no preview of its own.
///
/// An Outlook user expects every mail in the list to show how it begins. Much
/// advertising has a blank plain version, and then it is the text of the HTML.
/// A server can build its `preview` from that same blank version, so that is the
/// last resort.
fn preview(email: &Email, limit: usize) -> Option<String> {
    let mut parts = Vec::new();
    for (text, html) in body_runs(email) {
        let (plain, mut whole) = readable_start(email, &text);
        if has_text(&plain) {
            parts.extend(plain);
        } else {
            let (rich, rich_whole) = readable_start(email, &html);
            let found = has_text(&rich);
            // Blank for lack of a value is not the same as blank.
            whole = rich_whole && (whole || found);
            if found {
                parts.extend(rich);
            }
        }
        // What follows would read as if nothing were between them.
        if !whole {
            break;
        }
    }
    let start = bifrost_mime::excerpt(parts, limit);
    if !start.trim().is_empty() {
        return Some(start);
    }
    email
        .preview()
        .map(|preview| preview[..preview.floor_char_boundary(limit)].to_string())
        .or_else(|| {
            let lists = [email.text_body(), email.html_body()];
            let mut parts = lists.into_iter().flatten().flatten();
            parts.any(|part| is_html(part).is_some()).then_some(start)
        })
}

type Parts<'a> = Vec<&'a EmailBodyPart>;

/// The two body lists side by side, in runs that say the same. A part with one
/// form is in both lists (RFC 8621 section 4.1.4), so it is a run of its own and
/// separates the ones around it. So does an image that is in both. Two alternatives with nothing between them are
/// one run, as the lists do not tell where the first ends.
fn body_runs(email: &Email) -> impl Iterator<Item = (Parts<'_>, Parts<'_>)> {
    let text: Parts<'_> = email.text_body().unwrap_or_default().iter().collect();
    let html: Parts<'_> = email.html_body().unwrap_or_default().iter().collect();
    let mut shared = shared_ids(&text, &html);
    // With the order in doubt, a part could show twice.
    if shared != shared_ids(&html, &text) {
        shared.clear();
    }
    split_at(text, &shared)
        .into_iter()
        .zip(split_at(html, &shared))
}

fn shared_ids<'a>(these: &[&'a EmailBodyPart], those: &[&EmailBodyPart]) -> Vec<&'a str> {
    let those: HashSet<_> = those.iter().filter_map(|part| part.part_id()).collect();
    these
        .iter()
        .filter_map(|part| part.part_id())
        .filter(|id| those.contains(id))
        .collect()
}

fn split_at<'a>(parts: Parts<'a>, separators: &[&str]) -> Vec<Parts<'a>> {
    let separators: HashSet<_> = separators.iter().copied().collect();
    let mut runs = vec![Vec::new()];
    for part in parts {
        if part.part_id().is_some_and(|id| separators.contains(id)) {
            runs.extend([vec![part], Vec::new()]);
        } else if let Some(run) = runs.last_mut() {
            run.push(part);
        }
    }
    runs
}

/// The texts of `parts` up to the first that is cut or missing, and whether that
/// is all of them. Blank ones are left out, so that they take no room.
fn readable_start(email: &Email, parts: &[&EmailBodyPart]) -> (Vec<BodyPart>, bool) {
    let mut start = Vec::new();
    for part in parts {
        let Some(html) = is_html(part) else {
            continue;
        };
        let Some(value) = part.part_id().and_then(|id| email.body_value(id)) else {
            return (start, false);
        };
        let text = value.value().to_string();
        if !text.trim().is_empty() {
            start.push(if html {
                BodyPart::Html(text)
            } else {
                BodyPart::Plain(text)
            });
        }
        if value.is_truncated() {
            return (start, false);
        }
    }
    (start, true)
}

fn has_text(parts: &[BodyPart]) -> bool {
    !bifrost_mime::excerpt(parts.iter().cloned(), usize::MAX)
        .trim()
        .is_empty()
}

/// `Message::body_html`: all of the message, if any of it is HTML.
fn rich_body(email: &Email, incomplete: &mut bool) -> Option<Vec<BodyPart>> {
    let parts: Vec<_> = email
        .html_body()
        .unwrap_or_default()
        .iter()
        .filter_map(|part| Some((part, is_html(part)?)))
        .collect();
    if !parts.iter().any(|(_, html)| *html) {
        return None;
    }
    Some(
        parts
            .into_iter()
            .map(|(part, html)| {
                let value = body_value(email, part, incomplete).to_string();
                if html {
                    BodyPart::Html(value)
                } else {
                    BodyPart::Plain(value)
                }
            })
            .collect(),
    )
}

/// The server leaves an image out of `attachments` when both body lists have
/// it. `Message` shows text and HTML only, so the user would not learn of it.
fn add_unlisted_files<'a>(email: &'a Email, attachments: &mut Vec<&'a EmailBodyPart>) {
    let mut listed: std::collections::HashSet<_> = attachments
        .iter()
        .filter_map(|part| part.part_id())
        .collect();
    let bodies = [email.text_body(), email.html_body()];
    for part in bodies.into_iter().flatten().flatten() {
        if is_html(part).is_none()
            && let Some(id) = part.part_id()
            && listed.insert(id)
        {
            attachments.push(part);
        }
    }
}

pub(super) fn attachment_from_part(part: &EmailBodyPart) -> Option<MessageAttachment> {
    Some(MessageAttachment {
        filename: part.name().and_then(attachment_file_name),
        content_type: part.content_type().map(ToString::to_string),
        content_id: part.content_id().map(str::to_string),
        inline: part.content_disposition() == Some("inline"),
        size: part.size(),
        source: attachment_source(part)?,
        damaged: false,
    })
}

/// A part's content as an openable blob, unqualified.
fn attachment_source(part: &EmailBodyPart) -> Option<AttachmentSource> {
    Some(AttachmentSource::Blob(BlobHandle {
        id: BlobId(part.blob_id()?.to_string()),
        size: part.size(),
        content_type: part.content_type().map(ToString::to_string),
        digest: None,
        capabilities: BlobCapabilities {
            supports_range: false,
            supports_parallel: false,
            digest_available_pre_download: false,
            encoding: BlobEncoding::Raw8Bit,
        },
    }))
}

#[cfg(test)]
#[test]
fn hydration_treats_an_empty_thread_id_as_no_thread() {
    let email = serde_json::from_value(serde_json::json!({"id": "M1", "threadId": ""})).unwrap();
    let message = email_to_message(email, HydrationProjection::Headers);
    assert_eq!(message.thread_id, None);
}

#[cfg(test)]
mod body_tests {
    use super::*;
    use serde_json::{Value, json};

    fn read(text: Value, html: Value, values: Value, projection: HydrationProjection) -> Message {
        let email = serde_json::from_value(json!({
            "id": "m1", "preview": "sta\u{e6}rt",
            "textBody": text, "htmlBody": html, "bodyValues": values,
            "attachments": [{"partId": "9", "blobId": "same", "type": "image/png"}],
        }))
        .unwrap();
        email_to_message(email, projection)
    }

    fn part(id: &str, media_type: &str) -> Value {
        json!({"partId": id, "blobId": "same", "type": media_type})
    }

    fn values() -> Value {
        json!({"1": {"value": "a < b"}, "2": {"value": "plain"}, "3": {"value": "<p>html"}})
    }

    #[test]
    fn a_notice_and_the_message_below_it_show_in_both_forms() {
        let (notice, plain) = (part("1", "text/plain"), part("2", "text/plain"));
        let message = read(
            json!([notice, plain]),
            json!([notice, part("3", "TEXT/HTML")]),
            values(),
            HydrationProjection::Full,
        );
        assert_eq!(message.body_text.as_deref(), Some("a < b\nplain"));
        assert_eq!(
            message.body_html,
            Some(vec![
                BodyPart::Plain("a < b".into()),
                BodyPart::Html("<p>html".into())
            ])
        );
        assert!(!message.incomplete);
    }

    /// The server puts a message with one form in both lists.
    #[test]
    fn one_form_never_passes_for_the_other() {
        let plain = json!([part("1", "text/plain")]);
        let message = read(plain.clone(), plain, values(), HydrationProjection::Full);
        assert_eq!(message.body_text.as_deref(), Some("a < b"));
        assert_eq!(message.body_html, None);

        let html = json!([part("1", "text/plain"), part("3", "text/html")]);
        for present in [values(), json!({"1": {"value": "a < b"}})] {
            let complete = present.get("3").is_some();
            let message = read(
                html.clone(),
                html.clone(),
                present,
                HydrationProjection::Full,
            );
            assert_eq!(message.body_text, None);
            assert_eq!(message.body_html.unwrap().len(), 2);
            assert_eq!(message.incomplete, !complete);
        }
        let preview = read(
            html.clone(),
            html,
            values(),
            HydrationProjection::Preview(10),
        );
        assert_eq!(preview.body_text.as_deref(), Some("a < b\nhtml"));
        assert_eq!(preview.body_html, None);
    }

    fn excerpt(text: &Value, html: &Value, values: Value, limit: usize) -> Option<String> {
        let projection = HydrationProjection::Preview(limit);
        read(text.clone(), html.clone(), values, projection).body_text
    }

    #[test]
    fn a_preview_asks_for_enough_to_get_past_a_style_sheet() {
        for (projection, fetched, limit) in [
            (HydrationProjection::Headers, None, None),
            (HydrationProjection::Preview(0), None, None),
            (HydrationProjection::Preview(9), Some(true), Some(65_536)),
            (
                HydrationProjection::Preview(99_999),
                Some(true),
                Some(99_999),
            ),
            (HydrationProjection::Full, Some(true), None),
        ] {
            let request = message_request(EmailId::new("m1".to_string()), projection);
            let wire = serde_json::to_value(&request).unwrap();
            for field in ["fetchTextBodyValues", "fetchHTMLBodyValues"] {
                assert_eq!(wire[field].as_bool(), fetched, "{field}: {projection:?}");
            }
            assert_eq!(wire["maxBodyValueBytes"].as_u64(), limit, "{projection:?}");
        }
    }

    #[test]
    fn a_blank_plain_version_gives_way_to_the_html() {
        let notice = part("1", "text/plain");
        let (plain, rich) = (part("2", "text/plain"), part("3", "text/html"));
        let image = part("5", "image/png");
        let footer = part("4", "text/plain");
        let text = json!([notice, plain, image, footer]);
        let html = json!([notice, rich, image, footer]);
        let mail = |plain: Value, rich: Value| json!({"1": {"value": "notice"}, "2": plain, "3": rich, "4": {"value": "footer"}});
        let good = json!({"value": "<p>rich"});
        let blank = json!({"value": " \r\n"});
        let cut = |value: &str| json!({"value": value, "isTruncated": true});
        for (plain, rich, shown) in [
            (json!({"value": "plain"}), &good, "notice\nplain\nfooter"),
            (blank.clone(), &good, "notice\nrich\nfooter"),
            (json!(null), &good, "notice\nrich\nfooter"),
            (blank.clone(), &blank, "notice\nfooter"),
            // Nothing follows a gap.
            (cut("plain"), &good, "notice\nplain"),
            (blank.clone(), &cut("<p>rich"), "notice\nrich"),
            (blank.clone(), &cut("<style>p {"), "notice"),
            (cut(" "), &blank, "notice"),
        ] {
            let mut values = mail(plain, rich.clone());
            if values["2"].is_null() {
                values.as_object_mut().unwrap().remove("2");
            }
            let shown_now = excerpt(&text, &html, values.clone(), 99);
            assert_eq!(shown_now.as_deref(), Some(shown), "{values}");
        }
    }

    /// Nothing tells where the first alternative ends, so good plain text wins.
    #[test]
    fn two_alternatives_side_by_side_are_one_run() {
        let text = json!([part("1", "text/plain"), part("2", "text/plain")]);
        let html = json!([part("3", "text/html"), part("4", "text/html")]);
        let values = json!({
            "1": {"value": "good"}, "2": {"value": ""},
            "3": {"value": "<style>p {", "isTruncated": true}, "4": {"value": "late"}
        });
        assert_eq!(excerpt(&text, &html, values, 99).as_deref(), Some("good"));
    }

    #[test]
    fn a_part_shows_once_when_the_lists_disagree_on_the_order() {
        let (one, two) = (part("1", "text/plain"), part("2", "text/plain"));
        let blank = part("4", "text/plain");
        let text = json!([one, blank, two]);
        let html = json!([two, part("3", "text/html"), one]);
        let mut values = values();
        values["4"] = json!({"value": ""});
        let shown = excerpt(&text, &html, values, 99);
        assert_eq!(shown.as_deref(), Some("a < b\nplain"));
    }

    #[test]
    fn an_image_in_both_lists_separates_what_is_around_it() {
        let image = part("5", "image/png");
        let text = json!([part("1", "text/plain"), image, part("2", "text/plain")]);
        let html = json!([part("3", "text/html"), image, part("4", "text/html")]);
        let values = json!({
            "1": {"value": "good"}, "2": {"value": ""},
            "3": {"value": "no"}, "4": {"value": "<p>rich"}
        });
        let shown = excerpt(&text, &html, values, 99);
        assert_eq!(shown.as_deref(), Some("good\nrich"));
    }

    /// The preview of the server is the last resort, also within the limit.
    #[test]
    fn the_preview_of_the_server_stands_in_for_a_blank_excerpt() {
        let (text, html) = (
            json!([part("2", "text/plain")]),
            json!([part("3", "text/html")]),
        );
        let blank = json!({"2": {"value": ""}, "3": {"value": "<img src=x>"}});
        for values in [blank, json!({})] {
            let shown = excerpt(&text, &html, values.clone(), 99);
            assert_eq!(shown.as_deref(), Some("sta\u{e6}rt"));
            // The limit falls inside a character of two bytes.
            assert_eq!(excerpt(&text, &html, values, 4).as_deref(), Some("sta"));
        }
        // Blank parts take no room from what follows.
        let (first, text) = (part("2", "text/plain"), part("1", "text/plain"));
        let body = json!([first, text]);
        let padded = json!({"1": {"value": "a < b"}, "2": {"value": " \r\n"}});
        for html in [&body, &html] {
            let shown = excerpt(&body, html, padded.clone(), 5);
            assert_eq!(shown.as_deref(), Some("a < b"));
        }
        let none = json!([]);
        let shown = excerpt(&none, &none, json!({}), 99);
        assert_eq!(shown.as_deref(), Some("sta\u{e6}rt"));
        let text = json!([text]);
        assert_eq!(excerpt(&text, &html, json!({}), 0).as_deref(), Some(""));
    }

    /// An empty part is a complete and empty body, unlike a missing one.
    #[test]
    fn an_empty_value_is_a_body() {
        let plain = json!([part("1", "text/plain")]);
        let empty = json!({"1": {"value": ""}, "3": {"value": ""}});
        let html = json!([part("3", "text/html")]);
        let message = read(plain, html, empty, HydrationProjection::Full);
        assert_eq!(message.body_text.as_deref(), Some(""));
        assert_eq!(message.body_html, Some(vec![BodyPart::Html(String::new())]));
        assert!(!message.incomplete);
        let none = read(json!([]), json!([]), json!({}), HydrationProjection::Full);
        assert_eq!((none.body_text, none.body_html), (None, None));
    }

    #[test]
    fn a_body_that_was_cut_is_incomplete() {
        let plain = json!([part("1", "text/plain"), part("2", "text/plain")]);
        for flag in ["isTruncated", "isEncodingProblem"] {
            let mut cut = values();
            cut["2"][flag] = json!(true);
            let message = read(plain.clone(), plain.clone(), cut, HydrationProjection::Full);
            assert!(message.incomplete, "{flag}");
        }
        let preview = read(
            plain.clone(),
            plain,
            values(),
            HydrationProjection::Preview(7),
        );
        assert_eq!(preview.body_text.as_deref(), Some("a < b\np"));
        // The caller asked for an excerpt.
        assert!(!preview.incomplete);
    }

    #[test]
    fn an_image_among_the_body_parts_is_listed_once() {
        let body = json!([
            part("1", "text/plain"),
            part("5", "image/png"),
            part("6", "image/png"),
            part("9", "image/png")
        ]);
        let message = read(
            body.clone(),
            body.clone(),
            values(),
            HydrationProjection::Full,
        );
        assert_eq!(message.body_text.as_deref(), Some("a < b"));
        assert_eq!(message.attachments.len(), 3);
        assert!(!message.incomplete);
        let preview = read(
            body.clone(),
            body,
            values(),
            HydrationProjection::Preview(9),
        );
        assert_eq!(preview.attachments.len(), 1);
    }
}

#[cfg(test)]
mod draft_part_tests {
    use super::*;
    use serde_json::json;

    fn email(keywords: serde_json::Value) -> Email {
        let image = |id: &str, location: &str| {
            json!({"partId": id, "blobId": "png", "type": "image/png", "size": 7, "name": "../a.png",
            "location": location, "headers": [
                {"name": "Content-Type", "value": " image/png"},
                {"name": "Content-Location", "value": format!(" {location}")}
            ]})
        };
        serde_json::from_value(json!({
            "id": "d1", "keywords": keywords,
            "bodyStructure": {"type": "multipart/mixed", "headers": [
                {"name": "Content-Type", "value": " multipart/mixed; boundary=\"b\""}
            ], "subParts": [
                {"partId": "1", "blobId": "hblob", "type": "text/html", "headers": [
                    {"name": "Content-Type", "value": " text/html"}
                ]},
                image("2", "https://x/a.png"),
                image("3", "https://x/b.png"),
            ]},
            // The reader list omits the images: draft parts do not read it.
            "attachments": []
        }))
        .unwrap()
    }

    /// A draft's removable parts come from its tree, one reference per
    /// occurrence, and each resolves in the editor; a non-draft has none.
    #[test]
    fn draft_parts_are_the_editor_occurrences_and_resolve_back() {
        let draft = email(json!({"$draft": true}));
        let message = email_to_message(draft.clone(), HydrationProjection::Full);
        assert!(message.attachments.is_empty());
        let parts = &message.draft_parts;
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].filename.as_deref(), Some("..a.png"));
        assert_eq!(
            parts
                .iter()
                .map(|part| part.content_location.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["https://x/a.png", "https://x/b.png"]
        );
        assert_ne!(
            parts[0].part, parts[1].part,
            "identical bytes, two occurrences"
        );
        let removals = parts
            .iter()
            .map(|part| super::super::draft_edit::Removal {
                part: part.part.part(),
                blob: part.part.blob(),
                headers: part.part.headers(),
            })
            .collect::<Vec<_>>();
        let root = draft.body_structure().unwrap();
        assert_eq!(
            super::super::draft_edit::resolve_removals(root, &removals).unwrap(),
            ["2", "3"]
        );

        let read = email(json!({"$seen": true}));
        assert!(
            email_to_message(read, HydrationProjection::Full)
                .draft_parts
                .is_empty()
        );
        let headers_only = email(json!({"$draft": true}));
        assert!(
            email_to_message(headers_only, HydrationProjection::Headers)
                .draft_parts
                .is_empty()
        );
    }
}
