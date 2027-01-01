//! Draft lifecycle (create, update, discard, send) and the
//! `DraftPatch` / `SendRequest` to Graph message-body projections.

use crate::account::GraphAccount;
use crate::account::GraphClient;
use crate::account::graph_error::{
    GraphErrorContext, into_account_error, unsupported_account_error,
};
use crate::account::mutate::skips_absent_message;
use crate::client::Resource;
use base64::Engine;
use bifrost_types::{
    AccountError, AccountOperation, Address, AttachmentInline, DraftHandle, DraftPatch,
};
use serde_json::{Map, Value, json};

use super::scheduled::{DraftStanding, SendQueue};

pub(crate) async fn draft_create(
    account: GraphAccount,
    patch: DraftPatch,
) -> Result<bifrost_types::Created<DraftHandle>, AccountError> {
    if patch
        .attachments_uploaded
        .as_ref()
        .is_some_and(|attachments| !attachments.is_empty())
    {
        return Err(unsupported_account_error(AccountOperation::DraftCreate));
    }
    let message = message_from_draft_patch(&patch, true, AccountOperation::DraftCreate)?;
    create_draft_message(account.mailboxes.primary(), message).await
}

/// Save an edit in place and return the handle that names the draft by its
/// Graph id, also when the caller named it by a lookup handle.
///
/// No write is replayed once it may have landed. The draft also opens in
/// Outlook and on the user's phone, and a second PATCH or property DELETE
/// would erase what was saved there since the first one.
pub(crate) async fn draft_update(
    account: GraphAccount,
    draft: DraftHandle,
    patch: DraftPatch,
) -> Result<DraftHandle, AccountError> {
    if patch.attachments_inline.is_some() || patch.attachments_uploaded.is_some() {
        return Err(unsupported_account_error(AccountOperation::DraftUpdate));
    }
    let message = message_from_draft_patch(&patch, false, AccountOperation::DraftUpdate)?;
    let cleared = cleared_threading_properties(&patch);
    let draft = open_draft(&account, &draft, AccountOperation::DraftUpdate).await?;
    let path = draft.path();
    let mut committed = 0;
    // A clear-only update has nothing to PATCH. Its DELETE finds out whether
    // the draft is still there.
    if cleared.is_empty() || message.as_object().is_some_and(|fields| !fields.is_empty()) {
        draft
            .client
            .patch(
                Resource::Outlook,
                &path,
                &message,
                bifrost_net::ReplayPolicy::Never,
            )
            .await
            .map_err(|error| draft.update_error(error, committed))?;
        draft.evict_etag();
        committed += 1;
    }
    for property in cleared {
        let property_path = format!(
            "{path}/singleValueExtendedProperties/{}",
            bifrost_net::url::encode_path_component(property)
        );
        match draft
            .client
            .delete(
                Resource::Outlook,
                &property_path,
                bifrost_net::ReplayPolicy::Never,
            )
            .await
        {
            Ok(()) => {
                draft.evict_etag();
                committed += 1;
            }
            // A 404 is either a property never set (already clear) or a
            // draft that is gone; only a draft still there makes it the
            // former, so a gone draft is never a saved clear. Nothing was
            // written, so nothing is counted.
            Err(error)
                if error.response_status() == Some(http::StatusCode::NOT_FOUND)
                    && draft.exists().await => {}
            Err(error) => return Err(draft.update_error(error, committed)),
        }
    }
    Ok(draft.handle)
}

/// Delete a draft, which leaves it recoverable in Deleted Items.
///
/// The state is read for a native handle too, because this is the one draft
/// door that could stop a queued send and answer `Ok`. Exchange keeps a
/// scheduled message under the id the caller knew its draft by, so a composer
/// that clears away its draft after scheduling would cancel mail the user
/// expects to go out. An Outlook user does stop a scheduled message by
/// deleting it, but that is a choice made on the message:
/// `cancel_scheduled_send` and the message delete doors serve it, and a cancel
/// also reports whether it was in time.
///
/// The check is an observation. A submission made after the read is still
/// stopped by the DELETE.
pub(crate) async fn draft_discard(
    account: GraphAccount,
    draft: DraftHandle,
) -> Result<(), AccountError> {
    let draft = admit_draft(&account, &draft, AccountOperation::DraftDiscard).await?;
    match draft.standing().await? {
        DraftStanding::Open => {}
        // It is where the user wanted it. A DELETE there could take away
        // their last copy.
        DraftStanding::Discarded => return Ok(()),
        DraftStanding::Absent => {
            draft.evict_etag();
            return Ok(());
        }
        standing @ (DraftStanding::Queued | DraftStanding::NotADraft) => {
            return Err(draft.refusal(&standing));
        }
    }
    let deleted = draft
        .client
        .delete(
            Resource::Outlook,
            &draft.path(),
            bifrost_net::ReplayPolicy::Never,
        )
        .await
        .map_err(|error| draft.error(error));
    match deleted {
        Err(error) if !skips_absent_message(&error, draft.operation) => Err(error),
        // Deleted, or gone since the read: a user discarding a draft that was
        // deleted or sent elsewhere has nothing left to do.
        _ => {
            draft.evict_etag();
            Ok(())
        }
    }
}

/// A draft one of the draft doors may address.
struct AdmittedDraft<'a> {
    account: &'a GraphAccount,
    client: &'a GraphClient,
    owner: Option<String>,
    native: DraftHandle,
    /// The owner-qualified native id. Failure records and results name the
    /// draft by it, never by the lookup handle it may have come from.
    handle: DraftHandle,
    /// The caller named it by a lookup handle.
    looked_up: bool,
    operation: AccountOperation,
}

/// Admit the handle of a draft door: route it to its owner, and resolve the
/// lookup handle a send returns when it never learned the id of its draft.
async fn admit_draft<'a>(
    account: &'a GraphAccount,
    draft: &DraftHandle,
    operation: AccountOperation,
) -> Result<AdmittedDraft<'a>, AccountError> {
    let (owner, native) = split_draft_handle(draft);
    let client = draft_client(account, owner, operation)?;
    let found = super::send::find_send_draft(client, owner, &native, operation).await?;
    let looked_up = found.is_some();
    let native = found.unwrap_or(native);
    Ok(AdmittedDraft {
        account,
        client,
        handle: DraftHandle(super::send::encode_scheduled_send_handle(owner, &native.0)),
        owner: owner.map(str::to_owned),
        native,
        looked_up,
        operation,
    })
}

/// Admit a draft to edit or send. A draft found by its lookup token is judged
/// first, since the message that still carries the token may be queued or
/// discarded by now. A native id goes to Graph unread: unlike a discard,
/// neither door can take a queued message away.
async fn open_draft<'a>(
    account: &'a GraphAccount,
    draft: &DraftHandle,
    operation: AccountOperation,
) -> Result<AdmittedDraft<'a>, AccountError> {
    let draft = admit_draft(account, draft, operation).await?;
    if draft.looked_up {
        let standing = draft.standing().await?;
        if standing != DraftStanding::Open {
            return Err(draft.refusal(&standing));
        }
    }
    Ok(draft)
}

impl AdmittedDraft<'_> {
    fn path(&self) -> String {
        format!(
            "{}/messages/{}",
            self.client.api_path_prefix(),
            bifrost_net::url::encode_path_component(&self.native.0)
        )
    }

    /// Drop the cached validator, which is keyed by the qualified id.
    fn evict_etag(&self) {
        self.account.etag_index.lock().remove(&self.handle.0);
    }

    async fn standing(&self) -> Result<DraftStanding, AccountError> {
        SendQueue::open(self.account, self.owner.as_deref(), self.operation)?
            .standing(&self.native.0)
            .await
    }

    /// The refusal of a message that is not open to a draft door. The server
    /// broke no contract: the handle outlived its draft.
    fn refusal(&self, standing: &DraftStanding) -> AccountError {
        let detail = match standing {
            DraftStanding::Queued => {
                "The message is waiting to be sent. Cancel the send to change or discard it."
            }
            DraftStanding::Discarded => "The draft is in Deleted Items.",
            _ => "The message is no longer a draft.",
        };
        unsupported_account_error(self.operation)
            .into_builder()
            .unsupported_reason(bifrost_types::UnsupportedReason::RequestShape)
            .scope(self.scope())
            .text(bifrost_types::DiagnosticText::user_safe(detail))
            .try_build()
            .expect("valid account error classification")
    }

    /// Whether Graph still has the draft under its id.
    async fn exists(&self) -> bool {
        let probe = format!("{}?$select=id", self.path());
        self.client
            .get_json::<Value>(Resource::Outlook, &probe)
            .await
            .is_ok_and(|answer| answer["id"].as_str() == Some(&self.native.0))
    }

    fn scope(&self) -> bifrost_types::ErrorScope {
        bifrost_types::ErrorScope::Message {
            id: bifrost_types::ObjectId(self.handle.0.clone()),
        }
    }

    fn error(&self, error: crate::error::GraphError) -> AccountError {
        into_account_error(
            error,
            GraphErrorContext::graph(self.operation).with_scope(self.scope()),
        )
    }

    /// The failure of one leg of an update, after `committed` writes Graph
    /// acknowledged.
    ///
    /// Every leg is `Blocking`. Another client may have edited the draft on
    /// top of a committed write, and the whole update sent again would erase
    /// that edit, whatever became of the leg that failed. The caller reads
    /// the draft again and saves what is still missing. With nothing
    /// committed a refusal is the bare leaf: the update has not touched the
    /// draft, so sending it again is the same save made later.
    fn update_error(&self, error: crate::error::GraphError, committed: usize) -> AccountError {
        use bifrost_types::{
            Application, PartialCommitBuilder, PrimaryLeg, StepEffect, StepReplay, StepTargets,
            TargetRef, TargetRole,
        };
        let leaf = self.error(error);
        let application = Application::from_leaf(&leaf);
        if application == Application::Uncertain {
            // The write may have given the draft a new version.
            self.evict_etag();
        } else if committed == 0 {
            return leaf;
        }
        let targets =
            StepTargets::complete(vec![TargetRef::new(TargetRole::Subject, self.scope())]);
        let mut record = PartialCommitBuilder::new(PrimaryLeg::new(
            StepEffect::Updated,
            targets.clone(),
            StepReplay::Blocking,
            application,
        ));
        for _ in 0..committed {
            record.committed(StepEffect::Updated, targets.clone(), StepReplay::Blocking);
        }
        super::common::finish_partial(leaf, record)
    }
}

/// Send an existing draft, optionally stamping a deferred-send time first.
///
/// This is also how a failed `send_message` is retried without piling up
/// drafts: its failure record names the draft it created by this handle
/// shape, and re-sending that draft here leaves exactly one draft however
/// many attempts fail - which is what an Outlook user retrying from the
/// Outbox sees. Failure records follow `send_message`'s, minus the create:
/// a definite failure with nothing committed in this call is the bare leaf
/// (the draft is untouched, the same call is the retry); a stamp committed
/// before a failed `/send` records that stamp; an uncertain leg records an
/// uncertain primary.
pub(crate) async fn draft_send(
    account: GraphAccount,
    draft: DraftHandle,
    scheduled: Option<std::time::SystemTime>,
) -> Result<bifrost_types::SubmissionRef, AccountError> {
    let operation = AccountOperation::DraftSend;
    if let Some(at) = scheduled {
        super::send::validate_send_time(at, operation)?;
    }
    let deferred = scheduled
        .map(|at| super::send::deferred_send_time_body(at, operation))
        .transpose()?;
    let draft = open_draft(&account, &draft, operation).await?;
    if let Some(body) = &deferred {
        super::send::stamp_deferred_send_time(
            &account,
            draft.owner.as_deref(),
            &draft.native,
            body,
            operation,
        )
        .await
        .map_err(|e| super::send::send_progress_error(e, &draft.handle, false, false, false))?;
    }
    send_draft_message(draft.client, &draft.native, operation)
        .await
        .map_err(|(error, application)| {
            super::send::submission_progress_error(
                error,
                &draft.handle,
                false,
                deferred.is_some(),
                application,
            )
        })?;
    draft.evict_etag();
    if deferred.is_some() {
        return Ok(bifrost_types::SubmissionRef::Scheduled(
            bifrost_types::ScheduledSendHandle(draft.handle.0),
        ));
    }
    Ok(super::send::sent_draft_correlation(&draft.native))
}

/// Split a draft handle into its owning mailbox and native Graph id. A draft
/// created for a send-as lives in the shared mailbox, so the handle a send
/// failure names for it is owner-qualified (the same codec as a scheduled-send
/// handle); a bare id is a draft in the primary mailbox, which is every handle
/// `draft_create` returns.
pub(super) fn split_draft_handle(draft: &DraftHandle) -> (Option<&str>, DraftHandle) {
    let (owner, native) = super::send::decode_scheduled_send_handle(&draft.0);
    (owner, DraftHandle(native.to_owned()))
}

/// The client that owns a draft. An owner no longer configured on the
/// account (a share removed since the handle was minted) is refused before
/// any request, never routed to the primary mailbox.
pub(super) fn draft_client<'a>(
    account: &'a GraphAccount,
    owner: Option<&str>,
    operation: AccountOperation,
) -> Result<&'a GraphClient, AccountError> {
    account
        .mailboxes
        .client_for_owner(owner)
        .map_err(|e| into_account_error(e, GraphErrorContext::graph(operation)))
}

/// A confirmed draft write invalidates the observed message validator. The
/// wire uses a native draft id, while the cache uses its mailbox-qualified id.
pub(super) async fn evict_draft_etag(
    account: &GraphAccount,
    owner: Option<&str>,
    draft: &DraftHandle,
) {
    let id = crate::account::foreign::qualify_with_owner(owner, &draft.0);
    account.etag_index.lock().remove(&id);
}

pub(super) fn message_from_send_request(
    request: &bifrost_types::SendRequest,
) -> Result<Value, AccountError> {
    let mut patch = DraftPatch::default();
    patch.from = request.from.clone().map(Some);
    // Outlook users selecting a personal identity expect it to supply From.
    // A shared send takes its default author from the mailbox instead.
    if request.from.is_none() && request.send_as.is_none() {
        patch.identity = request.identity.clone();
    }
    patch.to = Some(request.to.clone());
    patch.cc = Some(request.cc.clone());
    patch.bcc = Some(request.bcc.clone());
    patch.reply_to = Some(request.reply_to.clone());
    patch.subject = Some(request.subject.clone());
    patch.body_text = Some(request.body_text.clone());
    patch.body_html = Some(request.body_html.clone());
    patch.attachments_inline = Some(request.attachments_inline.clone());
    patch.attachments_uploaded = Some(request.attachments_uploaded.clone());
    patch.in_reply_to = request.in_reply_to.clone().map(Some);
    patch.references = Some(request.references.clone());
    let mut message = message_from_draft_patch(&patch, true, AccountOperation::Send)?;
    // RFC 8098 read receipt: Graph models this as the message-level
    // `isReadReceiptRequested` bit rather than a MIME header. Set it only
    // when requested so existing sends are unaffected.
    if request.request_read_receipt
        && let Some(map) = message.as_object_mut()
    {
        map.insert("isReadReceiptRequested".to_string(), Value::Bool(true));
    }
    Ok(message)
}

pub(super) fn message_from_draft_patch(
    patch: &DraftPatch,
    include_empty: bool,
    operation: AccountOperation,
) -> Result<Value, AccountError> {
    if patch
        .attachments_uploaded
        .as_ref()
        .is_some_and(|attachments| !attachments.is_empty())
    {
        return Err(unsupported_account_error(AccountOperation::DraftCreate));
    }
    let mut message = Map::new();
    let threading = threading_properties(patch, operation)?;
    if !threading.is_empty() {
        message.insert(
            "singleValueExtendedProperties".to_string(),
            Value::Array(threading),
        );
    }
    if let Some(from) = &patch.from {
        insert_nullable_address(&mut message, "from", from);
    } else if let Some(identity) = &patch.identity {
        // Graph identity ids are addresses. Outlook users expect selecting
        // one to change the saved From while an explicit edit takes precedence.
        message.insert("from".into(), graph_recipient(&Address::bare(&identity.0)));
    }
    insert_recipient_list(
        &mut message,
        "toRecipients",
        patch.to.as_ref(),
        include_empty,
    );
    insert_recipient_list(
        &mut message,
        "ccRecipients",
        patch.cc.as_ref(),
        include_empty,
    );
    insert_recipient_list(
        &mut message,
        "bccRecipients",
        patch.bcc.as_ref(),
        include_empty,
    );
    insert_recipient_list(
        &mut message,
        "replyTo",
        patch.reply_to.as_ref(),
        include_empty,
    );
    if let Some(subject) = &patch.subject {
        message.insert(
            "subject".to_string(),
            Value::String(subject.clone().unwrap_or_default()),
        );
    } else if include_empty {
        message.insert("subject".to_string(), Value::String(String::new()));
    }
    insert_body(&mut message, patch, include_empty, operation)?;
    if let Some(attachments) = &patch.attachments_inline {
        message.insert(
            "attachments".to_string(),
            Value::Array(
                attachments
                    .iter()
                    .map(graph_attachment_from_inline)
                    .collect::<Result<Vec<_>, _>>()?,
            ),
        );
    }
    Ok(Value::Object(message))
}

/// `PidTagInReplyToId`, the MAPI property Exchange renders as the outbound
/// `In-Reply-To` header (MS-OXCMAIL).
pub(super) const IN_REPLY_TO_PROPERTY_ID: &str = "String 0x1042";
/// `PidTagInternetReferences`, the MAPI property Exchange renders as the
/// outbound `References` header (MS-OXCMAIL).
pub(super) const REFERENCES_PROPERTY_ID: &str = "String 0x1039";

/// The reply-threading writes a patch asks for, as Graph extended properties.
///
/// Graph's JSON message refuses standard headers in `internetMessageHeaders`
/// (only `x-` names are accepted), and `createReply` needs the parent's Graph
/// id in this mailbox, which a request carrying only Message-IDs does not
/// have. The two MAPI properties Exchange itself maps to `In-Reply-To` and
/// `References` are writable on create and PATCH alike, so a reply threads
/// for its recipients on every structured door: an Outlook user answering a
/// message expects the answer to join that conversation, and silently
/// dropping the headers is the one wrong outcome.
///
/// In-Reply-To goes out verbatim after rejecting blank values and control
/// characters. References uses the shared entry rule and writes each id in
/// exactly one angle-bracket pair so a bare id survives header read-back.
/// A clear emits nothing here; `draft_update` deletes the property after any
/// PATCH.
fn threading_properties(
    patch: &DraftPatch,
    operation: AccountOperation,
) -> Result<Vec<Value>, AccountError> {
    let mut properties = Vec::new();
    if let Some(Some(in_reply_to)) = &patch.in_reply_to {
        let value = threading_value(std::slice::from_ref(in_reply_to), "in_reply_to", operation)?;
        properties.push(json!({ "id": IN_REPLY_TO_PROPERTY_ID, "value": value }));
    }
    if let Some(references) = patch.references.as_ref().filter(|r| !r.is_empty()) {
        if let Some(fault) = references
            .iter()
            .find_map(|id| bifrost_types::message_id::reference_entry_fault(id))
        {
            return Err(crate::account::graph_error::invalid_argument_account_error(
                operation,
                "references",
                fault,
            ));
        }
        let value = bifrost_types::message_id::references_value(references);
        properties.push(json!({ "id": REFERENCES_PROPERTY_ID, "value": value }));
    }
    Ok(properties)
}

fn threading_value(
    ids: &[String],
    field: &'static str,
    operation: AccountOperation,
) -> Result<String, AccountError> {
    for id in ids {
        if id.trim().is_empty() || id.chars().any(char::is_control) {
            return Err(crate::account::graph_error::invalid_argument_account_error(
                operation,
                field,
                "message id is empty or contains a control character",
            ));
        }
    }
    Ok(ids.join(" "))
}

/// The threading properties a patch explicitly clears. A clear is a DELETE of
/// the property, not an empty value, which Exchange would render as an empty
/// header rather than none.
fn cleared_threading_properties(patch: &DraftPatch) -> Vec<&'static str> {
    let mut cleared = Vec::new();
    if matches!(patch.in_reply_to, Some(None)) {
        cleared.push(IN_REPLY_TO_PROPERTY_ID);
    }
    if patch.references.as_ref().is_some_and(Vec::is_empty) {
        cleared.push(REFERENCES_PROPERTY_ID);
    }
    cleared
}

pub(super) fn insert_nullable_address(
    map: &mut Map<String, Value>,
    key: &str,
    address: &Option<Address>,
) {
    let value = address.as_ref().map(graph_recipient).unwrap_or(Value::Null);
    map.insert(key.to_string(), value);
}

pub(super) fn insert_recipient_list(
    map: &mut Map<String, Value>,
    key: &str,
    addresses: Option<&Vec<Address>>,
    include_empty: bool,
) {
    if let Some(addresses) = addresses {
        map.insert(
            key.to_string(),
            Value::Array(addresses.iter().map(graph_recipient).collect()),
        );
    } else if include_empty {
        map.insert(key.to_string(), Value::Array(Vec::new()));
    }
}

/// Write the one body Graph stores. `include_empty` is a create, which has no
/// stored body to lose.
///
/// A supplied form always wins over a cleared one: a send names both, so a
/// plain text mail arrives here with its HTML cleared, and its recipient must
/// not get an empty message.
///
/// An update that clears one form and leaves the other out is refused. It says
/// what is gone and not what remains, and Graph has no second form to keep. The
/// caller may be sending back the `None` it read, or the user may have deleted
/// the text. An Outlook user expects to find what they wrote, and expects
/// deleted text to be gone, so neither guess may be reported as saved. Reading
/// the draft first does not settle it: a read tells which form the server
/// reports now, not what the user did.
fn insert_body(
    map: &mut Map<String, Value>,
    patch: &DraftPatch,
    include_empty: bool,
    operation: AccountOperation,
) -> Result<(), AccountError> {
    let body = match (&patch.body_html, &patch.body_text) {
        (Some(Some(html)), _) => Some(("HTML", html.clone())),
        (_, Some(Some(text))) => Some(("Text", text.clone())),
        (Some(None), None) | (None, Some(None)) if !include_empty => {
            return Err(crate::account::graph_error::lone_body_clear_refused(
                operation,
            ));
        }
        (Some(None), _) => Some(("HTML", String::new())),
        (None, Some(None)) => Some(("Text", String::new())),
        (None, None) if include_empty => Some(("Text", String::new())),
        (None, None) => None,
    };
    if let Some((content_type, content)) = body {
        map.insert(
            "body".to_string(),
            json!({ "contentType": content_type, "content": content }),
        );
    }
    Ok(())
}

pub(super) fn graph_recipient(address: &Address) -> Value {
    let mut email = Map::new();
    email.insert(
        "address".to_string(),
        Value::String(address.address.clone()),
    );
    if let Some(name) = &address.name {
        email.insert("name".to_string(), Value::String(name.clone()));
    }
    json!({ "emailAddress": email })
}

pub(super) fn graph_attachment_from_inline(
    attachment: &AttachmentInline,
) -> Result<Value, AccountError> {
    let content_bytes = base64::engine::general_purpose::STANDARD.encode(&attachment.data);
    let mut obj = json!({
        "@odata.type": "#microsoft.graph.fileAttachment",
        "name": attachment.filename.clone(),
        "contentType": attachment.mime.clone(),
        "isInline": attachment.inline,
        "contentBytes": content_bytes
    });
    // Stamp the contentId so a `cid:` reference in the HTML body resolves
    // to this fileAttachment (Graph's inline-image linkage). Bare value,
    // angle brackets stripped, matching the structured-send contract.
    let content_id = attachment
        .content_id
        .as_deref()
        .map(|cid| {
            cid.trim()
                .trim_matches(|c| c == '<' || c == '>')
                .to_string()
        })
        .filter(|cid| !cid.is_empty());
    if let Some(content_id) = content_id
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("contentId".to_string(), Value::String(content_id));
    }
    Ok(obj)
}

pub(super) async fn create_draft_message(
    client: &GraphClient,
    message: Value,
) -> Result<bifrost_types::Created<DraftHandle>, AccountError> {
    let created = post_draft_message(client, &message).await.map_err(|e| {
        into_account_error(e, GraphErrorContext::graph(AccountOperation::DraftCreate))
    })?;
    // Only an absent, null or empty id in an object answer is an
    // unidentified success. A non-object answer, or an id of the wrong JSON
    // type, is a success this client cannot read, so it stays an error with
    // unreadable-success evidence, as a create answer that fails to decode
    // does on every other create door (`account::created::CreateAnswer`).
    let unreadable = |detail| {
        crate::account::graph_error::protocol_violation(
            bifrost_types::ProtocolErrorKind::ParseFailed,
            AccountOperation::DraftCreate,
            None,
            bifrost_types::AttemptCause::unreadable_success(),
            detail,
        )
    };
    let Some(answer) = created.as_object() else {
        return Err(unreadable(
            "Graph draft create returned a non-object answer",
        ));
    };
    let id = match answer.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) => Some(id.clone()),
        Some(_) => return Err(unreadable("Graph draft create returned a non-string id")),
    };
    Ok(crate::account::created::created_or_unidentified(
        id,
        AccountOperation::DraftCreate,
        "Graph draft create did not return a usable id",
    )
    .map(DraftHandle))
}

/// POST a new draft and retain native error evidence for the calling leg.
pub(super) async fn post_draft_message(
    client: &GraphClient,
    message: &Value,
) -> Result<Value, crate::error::GraphError> {
    let path = format!("{}/messages", client.api_path_prefix());
    client
        .post(
            Resource::Outlook,
            &path,
            message,
            bifrost_net::ReplayPolicy::Never,
        )
        .await
}

pub(super) async fn send_draft_message(
    client: &GraphClient,
    draft: &DraftHandle,
    operation: AccountOperation,
) -> Result<(), (AccountError, bifrost_types::Application)> {
    let path = format!(
        "{}/messages/{}/send",
        client.api_path_prefix(),
        bifrost_net::url::encode_path_component(&draft.0)
    );
    client
        .post_empty(Resource::Outlook, &path, bifrost_net::ReplayPolicy::Never)
        .await
        .map_err(|error| {
            let status = submission_status(&error);
            let leaf = into_account_error(error, GraphErrorContext::graph(operation));
            let application = bifrost_types::Application::from_http_submission(&leaf, status);
            (leaf, application)
        })
}

pub(super) fn submission_status(error: &crate::error::GraphError) -> Option<u16> {
    use crate::error::GraphError;
    match error {
        GraphError::Response(response) => Some(response.status.as_u16()),
        GraphError::MailboxContext { source, .. } => submission_status(source),
        GraphError::Net(error) => match error.terminal() {
            bifrost_net::Error::Status { code, .. } => Some(code.as_u16()),
            bifrost_net::Error::RetryBudgetExhausted { final_response, .. } => final_response
                .as_ref()
                .map(|response| response.status.as_u16()),
            _ => None,
        },
        _ => None,
    }
}
