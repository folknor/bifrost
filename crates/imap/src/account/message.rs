//! Typed message and thread hydration, including MIME body projection.

use super::error::{expunged_message, folder_err, folder_preflight_err};
use super::mail_actions::IMPORTANCE_KEYWORD;
use super::message_targets::{ThreadScope, group_by_folder, pim_operand, resolve_thread_members};
use super::{DecodedObjectId, ImapAccount, decode_object_id, selected_uidvalidity};
use crate::types::{FetchAttr, MailboxName};
use bifrost_mime::{
    AttachmentContent, DecodedBody, Defect, MimeLimits, SelectOptions, first_message_id,
    parse_message_with_limits, select_body_with, select_excerpt,
};
use bifrost_types::hydration::{
    AttachmentSource, HydrationProjection, Importance, Message, MessageAttachment, ThreadHydration,
};
use bifrost_types::ids::{ObjectId, ThreadId};
use bifrost_types::{AccountError, AccountFuture, AccountOperation};

pub(crate) fn thread_hydrate(
    account: ImapAccount,
    thread: ThreadId,
) -> AccountFuture<Result<ThreadHydration, AccountError>> {
    Box::pin(async move {
        account.capabilities.pim_methods.gate(
            AccountOperation::HydrateThread,
            bifrost_types::Protocol::Imap,
        )?;
        let members = resolve_thread_members(
            &account,
            &thread,
            ThreadScope::Account,
            AccountOperation::HydrateThread,
        )
        .await?;
        let messages = hydrate_decoded(
            &account,
            members,
            HydrationProjection::Full,
            AccountOperation::HydrateThread,
        )
        .await?;
        Ok(ThreadHydration {
            id: thread,
            messages,
        })
    })
}

pub(crate) fn message_hydrate(
    account: ImapAccount,
    message: ObjectId,
    projection: HydrationProjection,
) -> AccountFuture<Result<Message, AccountError>> {
    Box::pin(async move {
        account.capabilities.pim_methods.gate(
            AccountOperation::HydrateMessage,
            bifrost_types::Protocol::Imap,
        )?;
        let decoded = decode_object_id(&message, AccountOperation::HydrateMessage)?;
        // The canonical spelling of the requested id, compared against the
        // ids `fetch_to_message` mints. `hydrate_decoded` already drops
        // FETCH responses for UIDs nobody asked about; picking by id rather
        // than by position keeps the answer right independently of that.
        // The answer then carries the id as submitted (a legacy `imap1` or
        // non-canonical spelling included), so the caller gets back the key
        // it asked under, matching the batch hydration lane.
        let wanted = decoded.message.object_id();
        let messages = hydrate_decoded(
            &account,
            vec![decoded],
            projection,
            AccountOperation::HydrateMessage,
        )
        .await?;
        let mut found = messages
            .into_iter()
            .find(|hydrated| hydrated.id == wanted)
            .ok_or_else(|| expunged_message(message.clone()))?;
        found.id = message;
        Ok(found)
    })
}

async fn hydrate_decoded(
    account: &ImapAccount,
    ids: Vec<DecodedObjectId>,
    projection: HydrationProjection,
    op: AccountOperation,
) -> Result<Vec<Message>, AccountError> {
    let mut messages = Vec::new();
    for (folder, ids) in group_by_folder(ids) {
        let walk = account.begin_walk(&folder);
        let err = folder_err(&walk, op);
        let preflight = folder_preflight_err(&walk, op);
        for (wanted, ids) in super::by_generation(ids, |id| id.held) {
            let super::Opened {
                conn,
                selected,
                held,
                ..
            } = account
                .open_walk(
                    &walk,
                    super::SelectPurpose::Read,
                    super::Intent::Redeem(wanted),
                )
                .await
                .map_err(preflight)?;
            let uidvalidity = selected_uidvalidity(&selected.mailbox).map_err(preflight)?;
            let operand = pim_operand(
                valid_uids(
                    ids,
                    held,
                    account.wire_view(),
                    &selected.mailbox,
                    uidvalidity,
                    op,
                )?,
                op,
            )?;
            let Some(uid_set) = operand.uid_set() else {
                continue;
            };
            let mut attrs = attrs_for_hydration(projection);
            super::hydration::push_native_thread_attrs(
                &mut attrs,
                &conn.connection().server_profile(),
            );
            let fetches = conn
                .connection()
                .uid_fetch(uid_set.as_sequence_set(), &attrs, account.command_timeout())
                .await
                .map_err(err)?;
            let merged = super::get::merge_requested_fetches(fetches, operand.uids(), |_, _| {
                Ok::<(), crate::Error>(())
            })
            .map_err(err)?;
            merged.observe_outside(account.observer(&walk.name, conn.connection()));
            // An unanswered UID beside a UID-less row is settled by a
            // membership probe before anything reads it as gone. A live
            // message whose answer could not be attributed fails the whole
            // call: neither a single-message read nor a thread's member list
            // has a lane for one unhydratable member, and omitting it would
            // report a live message as expunged.
            let misses = merged.ambiguous_misses(operand.uids());
            if !misses.is_empty() {
                let present = super::get::still_present(
                    conn.connection(),
                    &misses,
                    account.command_timeout(),
                )
                .await
                .map_err(err)?;
                if let Some(uid) = misses.iter().find(|uid| present.contains(uid)) {
                    return Err(err(super::get::unattributed_answer(*uid)));
                }
            }
            let shared_owner = account
                .folders
                .get(&folder)
                .and_then(|entry| entry.shared_owner.clone());
            // Opening shared mail must preserve the mailbox view inventory
            // assigned it, including its discovered owner annotation.
            for fetch in merged.rows.into_values() {
                let mut message = fetch_to_message_in(
                    &folder,
                    held,
                    account.wire_view(),
                    uidvalidity,
                    fetch,
                    projection,
                )
                .map_err(err)?;
                if let Some(owner) = &shared_owner {
                    message
                        .memberships
                        .push(bifrost_types::MembershipScope::Owner(owner.clone()));
                }
                messages.push(message);
            }
        }
    }
    messages.sort_by(|a, b| a.id.0.cmp(&b.id.0));
    Ok(messages)
}

fn valid_uids(
    ids: Vec<DecodedObjectId>,
    held: Option<super::envelope::HeldGeneration>,
    view: super::envelope::WireView,
    selected: &crate::types::SelectedMailbox,
    uidvalidity: crate::types::UidValidity,
    op: AccountOperation,
) -> Result<Vec<u32>, AccountError> {
    let mut uids = Vec::new();
    for id in ids {
        if !super::admits(held, view, selected, uidvalidity, &id) {
            // This is the hydration read guard. Writes use the shared
            // mutation engine's per-target stale-epoch classification.
            return Err(super::error::uidvalidity_changed_error(op, &id.folder));
        }
        uids.push(id.uid.get());
    }
    Ok(uids)
}

fn body_for_hydration(projection: HydrationProjection) -> super::hydration::BodySelection {
    use super::hydration::BodySelection;
    match projection {
        HydrationProjection::Headers => BodySelection::Start { text: None },
        HydrationProjection::Preview(limit) => BodySelection::Start { text: Some(limit) },
        HydrationProjection::Full | HydrationProjection::FullWithBlobs => BodySelection::Whole,
        // Not dead code: `HydrationProjection` is `#[non_exhaustive]` and that
        // attribute is scoped per crate, so a match in bifrost-imap on an enum
        // defined in bifrost-types needs a wildcard even when the named arms
        // are exhaustive in practice.
        _ => BodySelection::Start { text: None },
    }
}

fn attrs_for_hydration(projection: HydrationProjection) -> Vec<FetchAttr> {
    super::hydration::FetchSelection {
        flags: true,
        // The header says the same, and more. See `fetch_to_message_in`.
        envelope: false,
        size: true,
        modseq: false,
        body: body_for_hydration(projection),
    }
    .attributes()
}

#[cfg(test)]
fn fetch_to_message(
    folder: &MailboxName,
    uidvalidity: crate::types::UidValidity,
    fetch: crate::types::FetchResponse,
    projection: HydrationProjection,
) -> Result<Message, crate::Error> {
    fetch_to_message_in(
        folder,
        None,
        super::envelope::WireView::Legacy,
        uidvalidity,
        fetch,
        projection,
    )
}

fn fetch_to_message_in(
    folder: &MailboxName,
    held: Option<super::envelope::HeldGeneration>,
    view: super::envelope::WireView,
    uidvalidity: crate::types::UidValidity,
    mut fetch: crate::types::FetchResponse,
    projection: HydrationProjection,
) -> Result<Message, crate::Error> {
    let uid = fetch.uid.and_then(crate::types::Uid::new).ok_or_else(|| {
        crate::Error::Provider(crate::error::ProviderFailure::Missing(
            "FETCH response lacked a nonzero UID".into(),
        ))
    })?;
    // A user opening a message or conversation expects to see a failure
    // when the server omitted the requested content, since an empty message
    // would make the missing body and attachments look real.
    let raw = super::hydration::require_selected_body(&mut fetch, body_for_hydration(projection))?;
    // A forwarded message is one file here. Reading it would spend the part
    // limit of the message around it, and a file behind it could go missing.
    let limits = MimeLimits {
        opaque_rfc822: true,
        ..MimeLimits::default()
    };
    let parsed = parse_message_with_limits(&raw, limits);
    let body = match projection {
        // The excerpt says nothing about damage: most of it would be the cut of
        // the fetch. The full read tells what is wrong with the text.
        HydrationProjection::Preview(limit) => DecodedBody {
            text: select_excerpt(&parsed, limit),
            ..DecodedBody::default()
        },
        HydrationProjection::Full | HydrationProjection::FullWithBlobs => select_body_with(
            &parsed,
            SelectOptions {
                include_attachment_bytes: matches!(projection, HydrationProjection::FullWithBlobs),
                max_body_bytes: None,
                limits,
            },
        ),
        // The wildcard is required because the enum is `#[non_exhaustive]`
        // outside its defining crate.
        _ => DecodedBody::default(),
    };
    // Addresses come from the header and not from ENVELOPE. A server has to put
    // a malformed mailbox into ENVELOPE somehow. Dovecot makes up an address
    // such as `bob@MISSING_DOMAIN`, others send what looks like a group. The
    // user would reply to all without learning that somebody is left out, so the
    // shared reader of addresses decides, as for Gmail.
    let headers = &parsed.headers;
    let mut incomplete =
        body.incomplete || parsed.root.defects.contains(&Defect::HeaderBlockTooLarge);
    let mut addresses = |name| {
        let read = headers.read_addresses(name);
        incomplete |= read.incomplete;
        read.addresses
    };
    let [from, to, cc, bcc, reply_to] = ["From", "To", "Cc", "Bcc", "Reply-To"].map(&mut addresses);
    // Unlike inventory and hydration, a PIM read is a one-off display answer
    // that writes no cached flag state, so a reply missing FLAGS still shows
    // the message (with no flags) rather than hiding it: an enterprise user
    // asking for a message expects to see it. The sync lanes, whose output
    // would overwrite cached read/flagged state, are the strict ones.
    let flags = super::inventory::flags_set(fetch.flags.as_deref().unwrap_or(&[]));
    let importance = if flags.contains(IMPORTANCE_KEYWORD) {
        Importance::High
    } else {
        Importance::Normal
    };
    Ok(Message {
        id: super::envelope::mint_object_id(folder, held, view, uidvalidity, uid),
        thread_id: super::envelope::encode_server_thread_id(
            fetch.thread_id.as_deref(),
            fetch.gmail_thread_id,
        ),
        from,
        to,
        cc,
        bcc,
        reply_to,
        // Encoded words are decoded in every mode of the connection: these are
        // the bytes of the stored message, which the mode does not change.
        subject: headers
            .get_decoded("Subject")
            .map(|subject| subject.trim_end().to_owned()),
        date: headers.date("Date"),
        memberships: vec![super::membership_scope(folder)],
        importance,
        flags,
        body_text: body.text,
        body_html: body.html,
        attachments: body
            .attachments
            .into_iter()
            .map(|file| MessageAttachment {
                filename: file.filename,
                content_type: Some(file.content_type),
                content_id: file.content_id,
                inline: file.inline,
                size: file.size,
                source: match file.content {
                    AttachmentContent::Bytes(bytes) => AttachmentSource::Inline(bytes),
                    _ => AttachmentSource::None,
                },
                damaged: file.damaged,
            })
            .collect(),
        size_bytes: fetch.rfc822_size,
        in_reply_to: headers
            .get("In-Reply-To")
            .and_then(first_message_id)
            .map(str::to_owned),
        references: headers.references(),
        draft_parts: Vec::new(),
        incomplete,
    })
}

#[cfg(test)]
mod tests;
