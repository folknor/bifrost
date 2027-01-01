//! Gmail compose operations.

use super::super::error;
use super::{account_error_for, settle_delete, unsupported};
use crate::client::GmailClient;
use crate::encoding::decode_base64url_nopad;
use crate::types::{GmailDraft, GmailHeader};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bifrost_mime::BodySection;
use bifrost_types::{
    AccountError, AccountFuture, AccountStream, Address, Application, AttachmentHandle,
    AttachmentInline, DraftHandle, DraftPatch, ErrorScope, IdentityId, ObjectId,
    PartialCommitBuilder, PrimaryLeg, SendRequest, StepEffect, StepReplay, StepTargets, TargetRef,
    TargetRole,
};
use bytes::Bytes;
use std::sync::Arc;

use super::draft_edit::{edit_draft, normalize};
use super::hydrate::message_headers;

pub(crate) fn send_message(
    client: Arc<GmailClient>,
    default_address: String,
    request: SendRequest,
) -> AccountFuture<Result<ObjectId, AccountError>> {
    Box::pin(async move {
        if !request.attachments_uploaded.is_empty() {
            return Err(unsupported(
                bifrost_types::AccountOperation::AttachmentUpload,
            ));
        }
        if let Some(err) = scheduled_send_guard(&request) {
            return Err(err);
        }
        if let Some(err) = send_as_guard(&request) {
            return Err(err);
        }
        // `pim_methods.caller_message_id` is false on Gmail.
        request.refuse_caller_message_id(bifrost_types::Protocol::Gmail)?;
        let date = request.resolve_origination_date(bifrost_types::Protocol::Gmail)?;
        bifrost_types::message_id::validate_references(
            &request.references,
            bifrost_types::Protocol::Gmail,
            bifrost_types::AccountOperation::Send,
        )?;
        let doc = MailDocument::from_send(request, &default_address);
        let raw = render_message(&doc, &default_address, Some(date))?;
        let message = client
            .send_message(&raw, None)
            .await
            .map_err(|e| submission_error(e, error::GmailErrorContext::send(), None))?;
        Ok(ObjectId(message.id))
    })
}

pub(crate) fn send_raw_message(
    client: Arc<GmailClient>,
    raw: Bytes,
    _save_to_sent: Option<bool>,
) -> AccountFuture<Result<ObjectId, AccountError>> {
    Box::pin(async move {
        // Gmail `messages.send` takes the verbatim RFC 5322 octets as a
        // base64url (no-pad) string and learns recipients + Bcc from the
        // message headers. It always files the result in Sent, so
        // `save_to_sent` has no Gmail-side toggle (matches send_message).
        let headers = bifrost_mime::parse_message(&raw).headers;
        validate_header_recipients(&headers, bifrost_types::AccountOperation::Send)?;
        let encoded = URL_SAFE_NO_PAD.encode(&raw);
        let message = client
            .send_message(&encoded, None)
            .await
            .map_err(|e| submission_error(e, error::GmailErrorContext::send(), None))?;
        Ok(ObjectId(message.id))
    })
}

pub(crate) fn attachment_upload(
    _bytes: AccountStream<Result<Bytes, AccountError>>,
    _mime: String,
) -> AccountFuture<Result<AttachmentHandle, AccountError>> {
    Box::pin(async {
        Err(unsupported(
            bifrost_types::AccountOperation::AttachmentUpload,
        ))
    })
}

pub(crate) fn draft_create(
    client: Arc<GmailClient>,
    default_address: String,
    patch: DraftPatch,
) -> AccountFuture<Result<bifrost_types::Created<DraftHandle>, AccountError>> {
    Box::pin(async move {
        bifrost_types::message_id::validate_references(
            patch.references.as_deref().unwrap_or_default(),
            bifrost_types::Protocol::Gmail,
            bifrost_types::AccountOperation::DraftCreate,
        )?;
        let doc = MailDocument::from_draft_patch(patch, &default_address);
        let raw = render_message(&doc, &default_address, None)?;
        let draft = client.create_draft(&raw, None).await.map_err(|e| {
            account_error_for(
                e,
                error::GmailErrorContext::draft(bifrost_types::AccountOperation::DraftCreate),
            )
        })?;
        Ok(crate::account::created::created_or_unidentified(
            draft.id,
            "id",
            "created Gmail draft has no usable id",
            error::GmailErrorContext::draft(bifrost_types::AccountOperation::DraftCreate),
        )
        .map(DraftHandle))
    })
}

/// An edited draft that is still to be written.
pub(crate) struct EditedDraft {
    draft: DraftHandle,
    raw: String,
    thread_id: String,
}

/// Read the draft and apply the patch to it. `None` if that changes nothing.
/// Only [`draft_write`] writes, so a failure here can always be retried.
pub(crate) fn draft_edit(
    client: Arc<GmailClient>,
    default_address: String,
    draft: DraftHandle,
    patch: DraftPatch,
) -> AccountFuture<Result<Option<EditedDraft>, AccountError>> {
    Box::pin(async move {
        // Checked before the draft is fetched: a refused References edit is
        // the caller's, whatever the network does. Stored entries come back
        // split on whitespace, so only the patch's own entries can fail here.
        bifrost_types::message_id::validate_references(
            patch.references.as_deref().unwrap_or_default(),
            bifrost_types::Protocol::Gmail,
            bifrost_types::AccountOperation::DraftUpdate,
        )?;
        // Gmail has no upload door, so no handle can name anything here.
        if patch
            .attachments_uploaded
            .as_ref()
            .is_some_and(|handles| !handles.is_empty())
        {
            return Err(unsupported(
                bifrost_types::AccountOperation::AttachmentUpload,
            ));
        }
        let ctx = error::GmailErrorContext::draft(bifrost_types::AccountOperation::DraftUpdate);
        let Some(patch) = normalize(patch, &default_address) else {
            // Nothing to save. The user still learns if the draft is gone.
            client
                .get_draft(&draft.0, "minimal")
                .await
                .map_err(|e| account_error_for(e, ctx))?;
            return Ok(None);
        };
        let existing = client
            .get_draft(&draft.0, "raw")
            .await
            .map_err(|e| account_error_for(e, ctx.clone()))?;
        let edited = edit_draft(&raw_draft(&existing, &ctx)?, patch, &default_address)?;
        Ok(Some(EditedDraft {
            draft,
            raw: URL_SAFE_NO_PAD.encode(edited),
            thread_id: existing.message.thread_id,
        }))
    })
}

/// A save whose answer is lost may have landed, and another client may have
/// saved the draft since. The caller reads it before saving again.
pub(crate) const DRAFT_WRITE_SHUTDOWN_IDEMPOTENT: bool = false;

/// Write what [`draft_edit`] made.
pub(crate) fn draft_write(
    client: Arc<GmailClient>,
    edited: EditedDraft,
) -> AccountFuture<Result<(), AccountError>> {
    Box::pin(async move {
        client
            .update_draft(&edited.draft.0, &edited.raw, Some(&edited.thread_id))
            .await
            .map_err(|e| {
                account_error_for(
                    e,
                    error::GmailErrorContext::draft(bifrost_types::AccountOperation::DraftUpdate),
                )
            })?;
        Ok(())
    })
}

pub(crate) fn draft_discard(
    client: Arc<GmailClient>,
    draft: DraftHandle,
) -> AccountFuture<Result<(), AccountError>> {
    Box::pin(async move {
        settle_delete(
            client.delete_draft(&draft.0).await,
            error::GmailErrorContext::draft(bifrost_types::AccountOperation::DraftDiscard),
        )
    })
}

pub(crate) fn draft_send(
    client: Arc<GmailClient>,
    draft: DraftHandle,
    origination_date: Option<std::time::SystemTime>,
) -> AccountFuture<Result<ObjectId, AccountError>> {
    Box::pin(async move {
        let operation = bifrost_types::AccountOperation::DraftSend;
        let ctx = error::GmailErrorContext::draft(operation);
        let date = origination_date
            .map(|at| {
                bifrost_types::compose::validate_origination_date(
                    at,
                    bifrost_types::Protocol::Gmail,
                    operation,
                )
            })
            .transpose()?;
        let format = if date.is_some() { "raw" } else { "full" };
        let existing = client
            .get_draft(&draft.0, format)
            .await
            .map_err(|e| account_error_for(e, ctx.clone()))?;
        let replacement = if let Some(date) = date {
            let raw = raw_draft(&existing, &ctx)?;
            let date = bifrost_mime::format_rfc5322_date(date)?;
            Some(URL_SAFE_NO_PAD.encode(restamp_draft_date(&raw, &date)?))
        } else {
            let headers = message_headers(&existing.message);
            let to = checked_address_list(headers, "To", operation)?;
            let cc = checked_address_list(headers, "Cc", operation)?;
            let bcc = checked_address_list(headers, "Bcc", operation)?;
            bifrost_types::compose::validate_send_recipients(
                &to,
                &cc,
                &bcc,
                bifrost_types::Protocol::Gmail,
            )?;
            None
        };
        // A queued send keeps the user's press-Send time. Supply the edited
        // MIME in this POST, so a failed send needs no separate draft update.
        let message = client
            .send_draft(
                &draft.0,
                replacement
                    .as_deref()
                    .map(|raw| (raw, existing.message.thread_id.as_str())),
            )
            .await
            .map_err(|e| submission_error(e, ctx, Some(ObjectId(existing.message.id))))?;
        Ok(ObjectId(message.id))
    })
}

/// The octets of a draft read with `format=raw`.
fn raw_draft(draft: &GmailDraft, ctx: &error::GmailErrorContext) -> Result<Vec<u8>, AccountError> {
    draft
        .message
        .raw
        .as_deref()
        .ok_or_else(|| crate::Error::missing_field("raw", "Gmail draft omitted the raw message"))
        .and_then(decode_base64url_nopad)
        .map_err(|e| account_error_for(e, ctx.clone()))
}

fn restamp_draft_date(raw: &[u8], date: &str) -> Result<Vec<u8>, AccountError> {
    let operation = bifrost_types::AccountOperation::DraftSend;
    let malformed = || {
        account_error_for(
            crate::Error::invalid_request(operation, "malformed raw draft header block"),
            error::GmailErrorContext::draft(operation),
        )
    };
    let split = bifrost_mime::split_header_block(raw);
    let header = split.header;
    let tail = &raw[header.len()..];
    let headers = bifrost_mime::HeaderMap::parse(header);
    validate_header_recipients(&headers, operation)?;
    if headers.get("DKIM-Signature").is_some() {
        return Ok(raw.to_vec());
    }
    // The Date rewrite edits an unsigned stored draft only behind a real
    // boundary. Without one the bytes are ambiguous between a header-only
    // draft and a body run into its header, and a send does not guess.
    if split.separator.is_empty() || matches!(header.first(), Some(b' ' | b'\t')) {
        return Err(malformed());
    }
    let newline = if tail.starts_with(b"\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut result = format!("Date: {date}{newline}").into_bytes();
    let mut skip = false;
    for line in header.split_inclusive(|byte| *byte == b'\n') {
        if !matches!(line.first(), Some(b' ' | b'\t')) {
            // Older clients can leave whitespace before the colon. Remove those
            // Date fields too so recipients see only the requested send date.
            skip = line
                .iter()
                .position(|byte| *byte == b':')
                .is_some_and(|colon| line[..colon].trim_ascii_end().eq_ignore_ascii_case(b"date"));
        }
        if !skip {
            result.extend_from_slice(line);
        }
    }
    result.extend_from_slice(tail);
    Ok(result)
}

fn submission_error(
    error: crate::error::Error,
    context: error::GmailErrorContext,
    message: Option<ObjectId>,
) -> AccountError {
    fn net_status(error: &bifrost_net::Error) -> Option<u16> {
        match error.terminal() {
            bifrost_net::Error::Status { code, .. } => Some(code.as_u16()),
            bifrost_net::Error::RetryBudgetExhausted { final_response, .. } => final_response
                .as_ref()
                .map(|response| response.status.as_u16()),
            _ => None,
        }
    }
    let status = match &error {
        crate::error::Error::Response(response) => Some(response.status),
        crate::error::Error::Net(error) => net_status(error),
        crate::error::Error::ObservedNet(error) => net_status(&error.error),
        _ => None,
    };
    let error = account_error_for(error, context);
    let application = Application::from_http_submission(&error, status);
    if !status.is_some_and(|status| (500..600).contains(&status))
        || application != Application::Uncertain
    {
        return error;
    }
    // This is the message from the draft snapshot. A concurrent edit can
    // replace it before the POST, so it is only an observation starting point.
    let targets = message.map_or_else(StepTargets::unknown, |id| {
        StepTargets::at_least(vec![TargetRef::new(
            TargetRole::Subject,
            ErrorScope::Message { id },
        )])
    });
    error
        .into_builder()
        .partial_commit(PartialCommitBuilder::new(PrimaryLeg::new(
            StepEffect::Submitted,
            targets,
            StepReplay::Blocking,
            application,
        )))
        .try_build()
        .expect("valid uncertain Gmail submission")
}

fn checked_address_list(
    headers: &[GmailHeader],
    name: &str,
    operation: bifrost_types::AccountOperation,
) -> Result<Vec<Address>, AccountError> {
    let mut addresses = Vec::new();
    for header in headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case(name))
    {
        let parsed =
            bifrost_mime::parse_address_list_checked(&header.value).map_err(|rejected| {
                account_error_for(
                    crate::Error::invalid_request(
                        operation,
                        format!(
                            "draft {name} header contains {} unsupported address item(s)",
                            rejected.len()
                        ),
                    ),
                    error::GmailErrorContext::draft(operation),
                )
            })?;
        addresses.extend(parsed);
    }
    Ok(addresses)
}

// Gmail derives delivery recipients from these headers, including Bcc.
// Reject lossy parsing rather than silently submitting to only some recipients.
fn validate_header_recipients(
    headers: &bifrost_mime::HeaderMap,
    operation: bifrost_types::AccountOperation,
) -> Result<(), AccountError> {
    let read = |name: &str| {
        headers.addresses_checked(name).map_err(|_| {
            account_error_for(
                crate::Error::invalid_request(operation, "unsupported recipient address"),
                error::GmailErrorContext::base(operation),
            )
        })
    };
    bifrost_types::compose::validate_send_recipients(
        &read("To")?,
        &read("Cc")?,
        &read("Bcc")?,
        bifrost_types::Protocol::Gmail,
    )
}

#[derive(Debug, Clone, Default)]
struct MailDocument {
    identity: Option<IdentityId>,
    from: Option<Address>,
    to: Vec<Address>,
    cc: Vec<Address>,
    bcc: Vec<Address>,
    reply_to: Vec<Address>,
    subject: Option<String>,
    body: Vec<BodySection>,
    attachments_inline: Vec<AttachmentInline>,
    attachments_uploaded: Vec<AttachmentHandle>,
    in_reply_to: Option<String>,
    references: Vec<String>,
    /// RFC 8098 read-receipt request, carried from `SendRequest`.
    request_read_receipt: bool,
}

impl MailDocument {
    fn from_send(request: SendRequest, default_address: &str) -> Self {
        let mut doc = Self {
            identity: request.identity,
            from: request.from,
            to: request.to,
            cc: request.cc,
            bcc: request.bcc,
            reply_to: request.reply_to,
            subject: request.subject,
            body: BodySection::compose(request.body_text, request.body_html),
            attachments_inline: request.attachments_inline,
            attachments_uploaded: request.attachments_uploaded,
            in_reply_to: request.in_reply_to,
            references: request.references,
            request_read_receipt: request.request_read_receipt,
        };
        doc.ensure_from(default_address);
        doc
    }

    fn from_draft_patch(patch: DraftPatch, default_address: &str) -> Self {
        let mut doc = Self {
            identity: patch.identity,
            from: patch.from.flatten(),
            to: patch.to.unwrap_or_default(),
            cc: patch.cc.unwrap_or_default(),
            bcc: patch.bcc.unwrap_or_default(),
            reply_to: patch.reply_to.unwrap_or_default(),
            subject: patch.subject.flatten(),
            body: BodySection::compose(patch.body_text.flatten(), patch.body_html.flatten()),
            attachments_inline: patch.attachments_inline.unwrap_or_default(),
            attachments_uploaded: patch.attachments_uploaded.unwrap_or_default(),
            in_reply_to: patch.in_reply_to.flatten(),
            references: patch.references.unwrap_or_default(),
            // DraftPatch carries no read-receipt request; that field lives
            // on SendRequest only.
            request_read_receipt: false,
        };
        doc.ensure_from(default_address);
        doc
    }

    // Gmail identities are sendAsEmail addresses by API contract. They may be
    // aliases rather than the owning getProfile mailbox: users selecting a
    // shared or delegated sender expect that sender on the message. Do not
    // replace this identity with the mailbox coordination key.
    fn ensure_from(&mut self, default_address: &str) {
        if self.from.is_none() {
            let address = self
                .identity
                .as_ref()
                .map_or_else(|| default_address.to_string(), |id| id.0.clone());
            self.from = Some(Address::bare(address));
        }
    }
}

fn render_message(
    doc: &MailDocument,
    default_address: &str,
    // `Some(date)` renders a send stamped `date` (the caller's origination
    // date or now, resolved before any I/O) and requires a recipient;
    // `None` renders a draft.
    send_date: Option<jiff::Timestamp>,
) -> Result<String, AccountError> {
    if send_date.is_some() {
        bifrost_types::compose::validate_send_recipients(
            &doc.to,
            &doc.cc,
            &doc.bcc,
            bifrost_types::Protocol::Gmail,
        )?;
    }
    if !doc.attachments_uploaded.is_empty() {
        return Err(unsupported(
            bifrost_types::AccountOperation::AttachmentUpload,
        ));
    }

    let from = doc
        .from
        .clone()
        .unwrap_or_else(|| Address::bare(default_address.to_string()));
    // Gmail learns the Bcc recipients from the message headers (it strips
    // the Bcc header itself before delivery), so the Google path emits it.
    // Gmail mints its own Message-ID, so none is requested here.
    //
    // A send stamps `send_date`. A draft carries none: Gmail's
    // drafts.send transmits the stored draft, and whether Gmail refreshes a
    // supplied `Date` at that point is unverified, so a save-time stamp
    // could go out stale. Leaving it absent keeps what Gmail received
    // before.
    let composed = bifrost_mime::ComposedMessage {
        date: send_date,
        from: Some(&from),
        to: &doc.to,
        cc: &doc.cc,
        bcc: &doc.bcc,
        reply_to: &doc.reply_to,
        subject: doc.subject.as_deref(),
        body: &doc.body,
        attachments_inline: &doc.attachments_inline,
        in_reply_to: doc.in_reply_to.as_deref(),
        references: &doc.references,
        message_id: None,
        include_bcc_header: true,
        // RFC 8098 read receipt targets the resolved sender. Gmail honors
        // the header in the sent MIME. `None` when unrequested.
        disposition_notification_to: doc.request_read_receipt.then_some(&from),
    };
    let raw = bifrost_mime::render_rfc5322(&composed)?;
    Ok(URL_SAFE_NO_PAD.encode(&raw))
}

pub(super) fn refusal(
    operation: bifrost_types::AccountOperation,
    reason: bifrost_types::UnsupportedReason,
) -> AccountError {
    unsupported(operation)
        .into_builder()
        .unsupported_reason(reason)
        .try_build()
        .expect("valid reason on unsupported refusal")
}

/// Gmail's REST API has no scheduled-send lever; a scheduled request is
/// rejected `Unsupported(Send)` rather than silently sent now.
fn scheduled_send_guard(request: &SendRequest) -> Option<AccountError> {
    request.scheduled.is_some().then(|| {
        refusal(
            bifrost_types::AccountOperation::Send,
            bifrost_types::UnsupportedReason::ScheduledSendUnavailable,
        )
    })
}

/// A scheduled `draft_send`: Gmail has no scheduled-send model at all.
pub(crate) fn scheduled_draft_send_unsupported()
-> AccountFuture<Result<bifrost_types::SendReceipt, AccountError>> {
    Box::pin(async {
        Err(refusal(
            bifrost_types::AccountOperation::DraftSend,
            bifrost_types::UnsupportedReason::ScheduledSendUnavailable,
        ))
    })
}

pub(crate) fn cancel_scheduled_send_unsupported()
-> AccountFuture<Result<bifrost_types::CancelSendReceipt, AccountError>> {
    Box::pin(async {
        Err(refusal(
            bifrost_types::AccountOperation::CancelScheduledSend,
            bifrost_types::UnsupportedReason::ScheduledSendUnavailable,
        ))
    })
}

pub(crate) fn reschedule_send_unsupported()
-> AccountFuture<Result<bifrost_types::ScheduledSendHandle, AccountError>> {
    Box::pin(async {
        Err(refusal(
            bifrost_types::AccountOperation::RescheduleSend,
            bifrost_types::UnsupportedReason::ScheduledSendUnavailable,
        ))
    })
}

/// Gmail has no delegate-send REST surface in scope; a `send_as`
/// request is rejected `Unsupported(Send)` rather than silently sent
/// from the authenticated user's own mailbox.
fn send_as_guard(request: &SendRequest) -> Option<AccountError> {
    request.send_as.is_some().then(|| {
        refusal(
            bifrost_types::AccountOperation::Send,
            bifrost_types::UnsupportedReason::SendAsUnavailable,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::ok_json;
    use super::super::test_support::scripted_client;
    use super::*;
    use std::time::Duration;

    #[test]
    fn restamp_draft_date_replaces_obsolete_date_fields() {
        let raw = b"To: recipient@example.test\r\n\
                    Date : stale\r\n\tfolded date\r\n\
                    dAtE\t : also stale\r\n\
                    X-Date: keep\r\n\r\nDate : body";
        let date = "Thu, 01 Jan 1970 00:00:00 +0000";
        let expected = b"Date: Thu, 01 Jan 1970 00:00:00 +0000\r\n\
                         To: recipient@example.test\r\n\
                         X-Date: keep\r\n\r\nDate : body";

        assert_eq!(restamp_draft_date(raw, date).unwrap(), expected);
    }

    #[test]
    fn restamp_draft_date_needs_a_terminated_separator() {
        let date = "Thu, 01 Jan 1970 00:00:00 +0000";
        for raw in [
            &b"To: recipient@example.test\r\nbody"[..],
            b"To: recipient@example.test\r\n\r",
        ] {
            assert!(restamp_draft_date(raw, date).is_err(), "{raw:?}");
        }
        assert_eq!(
            restamp_draft_date(b"To: recipient@example.test\n\nbody", date).unwrap(),
            b"Date: Thu, 01 Jan 1970 00:00:00 +0000\nTo: recipient@example.test\n\nbody"
        );
    }

    #[tokio::test]
    async fn decoded_http_5xx_gates_raw_send_replay_on_observation() {
        let (client, script) = scripted_client(vec![bifrost_net::test_support::Canned::Response {
            status: http::StatusCode::INTERNAL_SERVER_ERROR,
            headers: http::header::HeaderMap::new(),
            body: Bytes::from_static(br#"{"error":{"code":500,"message":"backend error"}}"#),
        }]);
        let raw = Bytes::from_static(b"To: recipient@example.test\r\n\r\nbody");
        let error = send_raw_message(client, raw, None).await.unwrap_err();
        let record = error.partial_commit().unwrap();
        assert_eq!(record.primary().effect, Some(StepEffect::Submitted));
        assert_eq!(record.primary().application, Application::Uncertain);
        assert_eq!(
            record.plan().replay,
            bifrost_types::ReplaySafety::AfterObservation
        );
        assert_eq!(script.requests().len(), 1);
    }

    #[tokio::test]
    async fn raw_send_rejects_empty_or_lossy_recipients_before_dispatch() {
        for raw in [
            "From: sender@example.test\r\n\r\nbody",
            "To: kept@example.test, rejected-item\r\n\r\nbody",
        ] {
            let (client, script) = scripted_client(Vec::new());
            let error = send_raw_message(client, Bytes::from(raw), None)
                .await
                .expect_err("invalid recipients must not be submitted");
            assert_eq!(
                error.kind(),
                &bifrost_types::AccountErrorKind::Request(
                    bifrost_types::RequestErrorKind::Malformed,
                )
            );
            assert!(script.requests().is_empty());
        }
    }

    #[tokio::test]
    async fn raw_send_accepts_cc_or_bcc_and_preserves_octets() {
        for field in ["Cc", "Bcc"] {
            let (client, script) =
                scripted_client(vec![ok_json(br#"{"id":"sent","threadId":"thread"}"#)]);
            let raw = Bytes::from(format!("{field}: recipient@example.test\r\n\r\nbody"));
            let sent = send_raw_message(client, raw.clone(), None).await.unwrap();
            assert_eq!(sent.0, "sent");
            let requests = script.requests();
            assert_eq!(requests.len(), 1);
            let body: serde_json::Value =
                serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
            assert_eq!(body["raw"], URL_SAFE_NO_PAD.encode(&raw));
        }
    }

    #[tokio::test]
    async fn send_stamps_the_origination_date_and_refuses_one_out_of_range() {
        let (client, script) =
            scripted_client(vec![ok_json(br#"{"id":"sent","threadId":"thread"}"#)]);
        let mut request = SendRequest::default();
        request.to = vec![Address::bare("to@example.test")];
        // 2001-09-09T01:46:40.750Z: the fraction is floored away.
        request.origination_date = Some(
            std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000) + Duration::from_millis(750),
        );
        send_message(client, "me@example.test".into(), request)
            .await
            .expect("send");
        let requests = script.requests();
        let body: serde_json::Value =
            serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
        let raw = URL_SAFE_NO_PAD
            .decode(body["raw"].as_str().unwrap())
            .unwrap();
        assert!(
            raw.starts_with(b"Date: Sun, 9 Sep 2001 01:46:40 +0000\r\n"),
            "{}",
            String::from_utf8_lossy(&raw)
        );

        let (client, script) = scripted_client(Vec::new());
        let mut request = SendRequest::default();
        request.to = vec![Address::bare("to@example.test")];
        request.origination_date = Some(std::time::UNIX_EPOCH - Duration::from_secs(3_000_000_000));
        let error = send_message(client, "me@example.test".into(), request)
            .await
            .expect_err("a 1874 origination date is out of RFC 5322 range");
        assert_eq!(
            error.kind(),
            &bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed,)
        );
        assert!(script.requests().is_empty());
    }

    #[tokio::test]
    async fn draft_send_supplies_the_queued_date_with_replacement_mime() {
        use bifrost_net::test_support::Canned;

        let raw = b"To: recipient@example.test\r\nDate: old\r\n continued\r\n\r\nbody\r\n";
        let (client, script) = scripted_client(vec![
            Canned::Response {
                status: http::StatusCode::OK,
                headers: http::header::HeaderMap::new(),
                body: Bytes::from(
                    serde_json::json!({
                        "id": "draft",
                        "message": {"id": "message", "threadId": "thread", "raw": URL_SAFE_NO_PAD.encode(raw)}
                    })
                    .to_string(),
                ),
            },
            ok_json(br#"{"id":"sent","threadId":"thread"}"#),
        ]);
        draft_send(
            client,
            DraftHandle("draft".into()),
            Some(std::time::UNIX_EPOCH),
        )
        .await
        .unwrap();

        let requests = script.requests();
        assert_eq!(requests.len(), 2);
        let body: serde_json::Value =
            serde_json::from_slice(requests[1].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["id"], "draft");
        assert_eq!(body["message"]["threadId"], "thread");
        assert_eq!(
            URL_SAFE_NO_PAD
                .decode(body["message"]["raw"].as_str().unwrap())
                .unwrap(),
            b"Date: Thu, 1 Jan 1970 00:00:00 +0000\r\nTo: recipient@example.test\r\n\r\nbody\r\n"
        );
    }

    #[tokio::test]
    async fn stored_draft_send_rejects_empty_or_lossy_recipients_before_post() {
        for body in [
            br#"{"id":"draft","message":{"id":"message","threadId":"thread","payload":{"mimeType":"text/plain","headers":[]}}}"#.as_slice(),
            br#"{"id":"draft","message":{"id":"message","threadId":"thread","payload":{"mimeType":"text/plain","headers":[{"name":"To","value":"kept@example.test, rejected-item"}]}}}"#.as_slice(),
        ] {
            let (client, script) = scripted_client(vec![ok_json(body)]);
            let error = draft_send(client, DraftHandle("draft".into()), None).await.unwrap_err();
            assert_eq!(error.kind(), &bifrost_types::AccountErrorKind::Request(
                bifrost_types::RequestErrorKind::Malformed,
            ));
            let requests = script.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, http::Method::GET);
        }
    }

    #[tokio::test]
    async fn stored_draft_send_accepts_bcc_without_rewriting() {
        let (client, script) = scripted_client(vec![
            ok_json(br#"{"id":"draft","message":{"id":"message","threadId":"thread","payload":{"mimeType":"text/plain","headers":[{"name":"Bcc","value":"recipient@example.test"}]}}}"#),
            ok_json(br#"{"id":"sent","threadId":"thread"}"#),
        ]);
        assert_eq!(
            draft_send(client, DraftHandle("draft".into()), None)
                .await
                .unwrap()
                .0,
            "sent"
        );
        let requests = script.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, http::Method::GET);
        assert_eq!(requests[1].method, http::Method::POST);
        let body: serde_json::Value =
            serde_json::from_slice(requests[1].body.as_deref().unwrap()).unwrap();
        assert_eq!(body, serde_json::json!({"id": "draft"}));
    }

    #[tokio::test]
    async fn draft_update_refuses_a_references_entry_holding_whitespace_before_any_request() {
        let (client, script) = scripted_client(vec![]);
        let mut patch = DraftPatch::default();
        patch.references = Some(vec!["<a@b>".into(), "<c d@e>".into()]);
        let error = draft_edit(
            client,
            "sender@example.test".to_string(),
            DraftHandle("draft-1".to_string()),
            patch,
        )
        .await
        .err()
        .expect("an entry holding whitespace would read back as two ids");
        assert_eq!(
            error.kind(),
            &bifrost_types::AccountErrorKind::Request(bifrost_types::RequestErrorKind::Malformed)
        );
        assert_eq!(
            error.operation(),
            Some(bifrost_types::AccountOperation::DraftUpdate)
        );
        assert!(script.requests().is_empty());
    }

    /// Both permanent DELETEs take a 404 for the absence of what they name,
    /// and any other refusal stays an error of their own operation.
    #[tokio::test]
    async fn deleting_what_is_already_gone_is_done() {
        use bifrost_types::{AccountErrorKind, AccountOperation};

        for (status, reason, done) in [
            (404, "notFound", true),
            (404, "unknownReason", true),
            (404, "insufficientPermissions", false),
            (403, "forbidden", false),
            (500, "backendError", false),
        ] {
            for operation in [
                AccountOperation::DraftDiscard,
                AccountOperation::DeleteThread,
            ] {
                let body = serde_json::json!({"error": {
                    "code": status,
                    "message": "no",
                    "errors": [{"reason": reason, "message": "no"}],
                }});
                let (client, script) =
                    scripted_client(vec![bifrost_net::test_support::Canned::Response {
                        status: http::StatusCode::from_u16(status).unwrap(),
                        headers: http::header::HeaderMap::new(),
                        body: Bytes::from(body.to_string()),
                    }]);
                let (path, result) = if operation == AccountOperation::DraftDiscard {
                    let draft = DraftHandle("gone".into());
                    ("/drafts/gone", draft_discard(client, draft).await)
                } else {
                    let thread = bifrost_types::ThreadId("gone".into());
                    let trash = bifrost_types::ContainerId("TRASH".into());
                    let deleted = super::super::delete_thread(client, thread, Some(trash));
                    ("/threads/gone", deleted.await)
                };
                let label = format!("{operation:?} {status} {reason}: {result:?}");
                match result {
                    Ok(()) => assert!(done, "{label}"),
                    Err(error) => {
                        assert!(!done, "{label}");
                        assert_eq!(error.operation(), Some(operation), "{label}");
                        assert!(
                            !matches!(error.kind(), AccountErrorKind::NotFound(_)),
                            "{label}"
                        );
                    }
                }
                let requests = script.requests();
                assert_eq!(requests.len(), 1, "{label}");
                assert_eq!(requests[0].method, http::Method::DELETE, "{label}");
                assert!(requests[0].url.to_string().ends_with(path), "{label}");
            }
        }
    }

    /// A draft that is gone cannot be sent, so only the discard takes the miss.
    #[tokio::test]
    async fn sending_a_draft_that_is_gone_is_not_found() {
        let (client, _script) =
            scripted_client(vec![bifrost_net::test_support::Canned::Response {
                status: http::StatusCode::NOT_FOUND,
                headers: http::header::HeaderMap::new(),
                body: Bytes::from_static(
                    br#"{"error":{"code":404,"message":"no","errors":[{"reason":"notFound"}]}}"#,
                ),
            }]);
        let error = draft_send(client, DraftHandle("gone".into()), None)
            .await
            .unwrap_err();
        assert_eq!(
            error.kind(),
            &bifrost_types::AccountErrorKind::NotFound(bifrost_types::ResourceKind::Draft)
        );
    }

    #[test]
    fn address_list_respects_quoted_commas_and_escapes() {
        let parsed = bifrost_mime::parse_address_list(
            "\"Doe, John\" <jd@example.com>, plain@example.com, \
             \"Escaped \\\"Nick\\\", Esq.\" <nick@example.com>",
        );

        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].name.as_deref(), Some("Doe, John"));
        assert_eq!(parsed[0].address, "jd@example.com");
        assert_eq!(parsed[1].name, None);
        assert_eq!(parsed[1].address, "plain@example.com");
        assert_eq!(parsed[2].name.as_deref(), Some("Escaped \"Nick\", Esq."));
        assert_eq!(parsed[2].address, "nick@example.com");
    }

    #[test]
    fn scheduled_send_request_is_unsupported() {
        let mut request = SendRequest::default();
        request.scheduled = Some(std::time::SystemTime::now() + Duration::from_secs(600));
        let err = scheduled_send_guard(&request).expect("scheduled request must be rejected");
        assert_eq!(
            err.unsupported_reason(),
            Some(bifrost_types::UnsupportedReason::ScheduledSendUnavailable)
        );
        assert!(matches!(
            err.kind(),
            bifrost_types::AccountErrorKind::Unsupported(bifrost_types::AccountOperation::Send)
        ));

        // An immediate send passes the guard.
        assert!(scheduled_send_guard(&SendRequest::default()).is_none());
    }

    #[test]
    fn send_as_rejected_unsupported() {
        let mut request = SendRequest::default();
        request.send_as = Some(bifrost_types::SendAs::As(bifrost_types::PrincipalId(
            "shared@contoso.com".to_string(),
        )));
        let err = send_as_guard(&request).expect("send_as request must be rejected");
        assert_eq!(
            err.unsupported_reason(),
            Some(bifrost_types::UnsupportedReason::SendAsUnavailable)
        );
        assert!(matches!(
            err.kind(),
            bifrost_types::AccountErrorKind::Unsupported(bifrost_types::AccountOperation::Send)
        ));
        assert_eq!(err.operation(), Some(bifrost_types::AccountOperation::Send));

        // A personal send passes the guard.
        assert!(send_as_guard(&SendRequest::default()).is_none());
    }

    #[test]
    fn scheduled_send_capability_is_false() {
        let caps = crate::account::capabilities::gmail_capabilities();
        assert!(!caps.pim_methods.scheduled_send);
    }
}
