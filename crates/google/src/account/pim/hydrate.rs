//! Gmail hydrate operations.

use super::super::scopes::{ScopeCache, labels_for_flags};
use super::super::{blobs, error, flags};
use super::{account_error_for, non_negative_i64};
use crate::client::GmailClient;
use crate::encoding::decode_base64url_nopad;
use crate::headers::{find_header_value_case_insensitive, references_from_header};
use crate::types::{GmailHeader, GmailLabel, GmailMessage, GmailPayload};
use bifrost_mime::{
    AttachmentContent, ContentType, DecodedBody, HeaderMap, MimePart, PartBody, TransferEncoding,
    parse_content_type,
};
use bifrost_types::{
    AccountError, AccountFuture, Address, AttachmentSource, HydrationProjection, Importance,
    LabelId, MembershipScope, Message, MessageAttachment, ObjectId, ThreadHydration, ThreadId,
    attachment_file_name,
};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) fn thread_hydrate(
    client: Arc<GmailClient>,
    cache: ScopeCache,
    thread: ThreadId,
) -> AccountFuture<Result<ThreadHydration, AccountError>> {
    Box::pin(async move {
        let labels = labels_for_flags(&client, &cache).await.map_err(|error| {
            account_error_for(
                error,
                error::GmailErrorContext::hydrate_thread(thread.0.clone()),
            )
        })?;
        let context = error::GmailErrorContext::hydrate_thread(thread.0.clone());
        let gmail_thread = client
            .get_thread(&thread.0, "full")
            .await
            .map_err(|e| account_error_for(e, context.clone()))?;
        let mut messages = Vec::with_capacity(gmail_thread.messages.len());
        for message in &gmail_thread.messages {
            messages.push(
                message_from_gmail(
                    &client,
                    &labels,
                    message,
                    HydrationProjection::Full,
                    &context,
                )
                .await?,
            );
        }
        Ok(ThreadHydration {
            id: ThreadId(gmail_thread.id),
            messages,
        })
    })
}

pub(crate) fn message_hydrate(
    client: Arc<GmailClient>,
    cache: ScopeCache,
    message: ObjectId,
    projection: HydrationProjection,
) -> AccountFuture<Result<Message, AccountError>> {
    Box::pin(async move {
        let labels = labels_for_flags(&client, &cache).await.map_err(|error| {
            account_error_for(
                error,
                error::GmailErrorContext::hydrate_message(message.0.clone()),
            )
        })?;
        let format = match projection {
            HydrationProjection::Headers | HydrationProjection::Preview(_) => "metadata",
            HydrationProjection::Full | HydrationProjection::FullWithBlobs => "full",
            _ => "full",
        };
        let context = error::GmailErrorContext::hydrate_message(message.0.clone());
        let gmail_message = client
            .get_message(&message.0, format)
            .await
            .map_err(|e| account_error_for(e, context.clone()))?;
        message_from_gmail(&client, &labels, &gmail_message, projection, &context).await
    })
}

async fn message_from_gmail(
    client: &GmailClient,
    labels: &[GmailLabel],
    message: &GmailMessage,
    projection: HydrationProjection,
    context: &error::GmailErrorContext,
) -> Result<Message, AccountError> {
    let headers = message_headers(message);
    let body = match projection {
        HydrationProjection::Headers => DecodedBody::default(),
        HydrationProjection::Preview(limit) => DecodedBody {
            text: Some(message.snippet[..message.snippet.floor_char_boundary(limit)].to_string()),
            ..Default::default()
        },
        _ => {
            let with_bytes = matches!(projection, HydrationProjection::FullWithBlobs);
            selected_body(client, message, with_bytes, context).await?
        }
    };
    let mut incomplete = body.incomplete;
    let attachments = body
        .attachments
        .into_iter()
        .map(|file| MessageAttachment {
            filename: file.filename,
            content_id: file.content_id,
            inline: file.inline,
            size: file.size,
            source: match file.content {
                AttachmentContent::Bytes(bytes) => AttachmentSource::Inline(bytes),
                AttachmentContent::External(id) => AttachmentSource::Blob(blobs::blob_handle(
                    &message.id,
                    &id,
                    file.size,
                    file.content_type.clone(),
                )),
                _ => AttachmentSource::None,
            },
            content_type: Some(file.content_type),
            damaged: file.damaged,
        })
        .collect();
    let flags = flags::flag_set(&message.label_ids, labels);

    Ok(Message {
        id: ObjectId(message.id.clone()),
        thread_id: Some(ThreadId(message.thread_id.clone())),
        from: hydrated_address_list(headers, "From", &mut incomplete),
        to: hydrated_address_list(headers, "To", &mut incomplete),
        cc: hydrated_address_list(headers, "Cc", &mut incomplete),
        bcc: hydrated_address_list(headers, "Bcc", &mut incomplete),
        reply_to: hydrated_address_list(headers, "Reply-To", &mut incomplete),
        subject: header_from(headers, "Subject"),
        date: internal_date(&message.internal_date),
        memberships: message
            .label_ids
            .iter()
            .map(|id| MembershipScope::Label(LabelId(id.clone())))
            .collect(),
        flags,
        // Gmail has no importance field; always Normal.
        importance: Importance::Normal,
        body_text: body.text,
        body_html: body.html,
        attachments,
        draft_parts: Vec::new(),
        incomplete,
        size_bytes: message.size_estimate.and_then(non_negative_i64),
        in_reply_to: header_from(headers, "In-Reply-To"),
        references: references_from_header(header_from(headers, "References").as_deref()),
    })
}

// Users need readable mail even when one mailbox cannot be represented, but
// must see that the recipient list is incomplete before relying on reply-all.
// Preserve every repeated field in wire order, including accepted siblings.
fn hydrated_address_list(
    headers: &[GmailHeader],
    name: &str,
    incomplete: &mut bool,
) -> Vec<Address> {
    let mut addresses = Vec::new();
    for header in headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case(name))
    {
        let read = bifrost_mime::read_address_list(&header.value);
        *incomplete |= read.incomplete;
        addresses.extend(read.addresses);
    }
    addresses
}

/// What a reader sees of the message. The shared selector owns the policy, and
/// Gmail supplies the tree and the bytes.
async fn selected_body(
    client: &GmailClient,
    message: &GmailMessage,
    include_attachment_bytes: bool,
    context: &error::GmailErrorContext,
) -> Result<DecodedBody, AccountError> {
    let Some((mut parsed, incomplete)) = message.payload.as_ref().map(|payload| {
        let draft = message.label_ids.iter().any(|label| label == "DRAFT");
        gmail_mime_message(payload, draft)
    }) else {
        return Ok(DecodedBody {
            incomplete: true,
            ..Default::default()
        });
    };
    // One part at a time: when one is lost, an older version can take over, and
    // the other parts of the lost version are not needed.
    while let Some(part) = bifrost_mime::missing_body_mut(&mut parsed)
        .into_iter()
        .next()
    {
        let PartBody::External { id, size } = &part.body else {
            break;
        };
        part.body = match fetch_part(client, &message.id, id, *size, context).await {
            Ok(bytes) => PartBody::Leaf(bytes),
            // The user reads the rest and is told that something is missing, as
            // for any other damaged part. That includes a 404, which here says
            // nothing about the thread being read. What a retry, a login or an
            // administrator can fix is an error, since the whole message is
            // still to be had.
            Err(error) if error.recovery().is_item_local() => PartBody::Unavailable,
            Err(error) => return Err(error),
        };
    }
    let mut selected = bifrost_mime::select_body_with(
        &parsed,
        bifrost_mime::SelectOptions {
            include_attachment_bytes,
            ..Default::default()
        },
    );
    selected.incomplete |= incomplete;
    Ok(selected)
}

async fn fetch_part(
    client: &GmailClient,
    message_id: &str,
    attachment_id: &str,
    size: Option<u64>,
    context: &error::GmailErrorContext,
) -> Result<Vec<u8>, AccountError> {
    let fetched = client.get_attachment(message_id, attachment_id).await;
    fetched
        .and_then(|attachment| decode_part(&attachment.data, size))
        .map_err(|error| account_error_for(error, context.clone()))
}

/// Nothing where Gmail promised something is a loss, not an empty file. Other
/// differences from the stated size are no evidence: Gmail does not say what it
/// counts for text it has converted.
fn decode_part(data: &str, size: Option<u64>) -> crate::Result<Vec<u8>> {
    let bytes = decode_base64url_nopad(data)?;
    if bytes.is_empty() && size.is_some_and(|size| size > 0) {
        return Err(crate::Error::provider_response(
            crate::error::ProviderFault::ParseFailed,
            "Gmail part has a size but no content",
        ));
    }
    Ok(bytes)
}

/// The payload as a parsed message, and whether a forwarded message in it is
/// unavailable.
fn gmail_mime_message(payload: &GmailPayload, draft: bool) -> (bifrost_mime::ParsedMessage, bool) {
    let mut tree = Tree {
        draft,
        incomplete: false,
    };
    let root = gmail_mime_part(payload, &mut tree);
    let message = bifrost_mime::ParsedMessage {
        headers: root.headers.clone(),
        root,
        defects: Vec::new(),
    };
    (message, tree.incomplete)
}

struct Tree {
    /// Whether the message can be edited.
    draft: bool,
    /// Whether a forwarded message is unavailable. The selector cannot tell, as
    /// the parts inside take its place.
    incomplete: bool,
}

/// Gmail has already decoded Content-Transfer-Encoding. Preserve MIME metadata
/// and topology, but feed the selector those decoded bytes without decoding twice.
fn gmail_mime_part(part: &GmailPayload, tree: &mut Tree) -> MimePart {
    let header_block = part
        .headers
        .iter()
        .map(|header| format!("{}: {}\r\n", header.name, header.value))
        .collect::<String>();
    let headers = HeaderMap::parse(header_block.as_bytes());
    let content_type = gmail_content_type(&headers, &part.mime_type);
    let disposition = headers
        .get("Content-Disposition")
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    // A name can make a file of a part, and a draft edit reads it from the raw
    // message. So it comes from the same fields here, or the edit would take
    // text the user saw for a file.
    let filename = bifrost_mime::parse_message(format!("{header_block}\r\n").as_bytes())
        .root
        .filename
        .or_else(|| {
            // An attachment is a file without a name too, so Gmail's own name
            // for it changes only what the user reads. Not in a draft, whose
            // files an edit holds against the names in the raw message.
            (disposition == "attachment" && !tree.draft)
                .then(|| attachment_file_name(&part.filename))
                .flatten()
        });
    let is_multipart = content_type.ty == "multipart";
    let has_bytes = part.body.as_ref().is_some_and(|body| {
        body.attachment_id.is_some() || body.data.as_ref().is_some_and(|data| !data.is_empty())
    });
    let has_size = part
        .body
        .as_ref()
        .is_some_and(|body| body.size.is_some_and(|size| size > 0));
    // Gmail shows the parts of a forwarded message too, but that is one file.
    let body = if is_multipart && (!part.parts.is_empty() || !(has_bytes || has_size)) {
        PartBody::Multipart(gmail_children(part, tree))
    } else if !has_bytes && !part.parts.is_empty() {
        // The forwarded message itself cannot be opened. What Gmail shows of it
        // is not text of this message, so all of it is listed as files.
        tree.incomplete = true;
        let mut inside = gmail_children(part, tree);
        for child in &mut inside {
            child.disposition = "attachment".to_owned();
        }
        PartBody::Multipart(inside)
    } else {
        gmail_leaf(part)
    };
    MimePart {
        defects: Vec::new(),
        original_content_type: None,
        decoded_len: None,
        content_id: content_id_value(&headers),
        headers,
        content_type,
        encoding: TransferEncoding::Binary,
        disposition,
        filename,
        description: None,
        body,
    }
}

fn gmail_children(part: &GmailPayload, tree: &mut Tree) -> Vec<MimePart> {
    part.parts
        .iter()
        .map(|child| gmail_mime_part(child, tree))
        .collect()
}

fn gmail_leaf(part: &GmailPayload) -> PartBody {
    if let Some(body) = &part.body {
        if let Some(id) = &body.attachment_id {
            return PartBody::External {
                id: id.clone(),
                size: body.known_size(),
            };
        }
        if (body.data.is_some() || body.size == Some(0))
            && let Ok(bytes) =
                decode_part(body.data.as_deref().unwrap_or_default(), body.known_size())
        {
            return PartBody::Leaf(bytes);
        }
    }
    PartBody::Unavailable
}

/// Gmail built the tree with the type it states, so that one counts. The
/// parameters are only in the header. The tolerant parser turns a malformed
/// header into text/plain, which would make a file part of the text.
fn gmail_content_type(headers: &HeaderMap, mime_type: &str) -> ContentType {
    let stated = parse_content_type(mime_type);
    let Some(declared) = headers.get("Content-Type").map(parse_content_type) else {
        return stated;
    };
    // Gmail states no parameters, so this is the parser's answer to nonsense.
    if stated == ContentType::text_plain_us_ascii() {
        return declared;
    }
    ContentType {
        params: declared.params,
        ..stated
    }
}

fn content_id_value(headers: &HeaderMap) -> Option<String> {
    headers
        .get("Content-ID")
        .map(|value| value.trim().trim_matches(['<', '>']).trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub(super) fn message_headers(message: &GmailMessage) -> &[GmailHeader] {
    message
        .payload
        .as_ref()
        .map_or(&[] as &[GmailHeader], |payload| payload.headers.as_slice())
}

pub(super) fn header_from(headers: &[GmailHeader], name: &str) -> Option<String> {
    find_header_value_case_insensitive(
        headers,
        name,
        |header| header.name.as_str(),
        |header| header.value.as_str(),
    )
}

fn internal_date(value: &Option<String>) -> Option<SystemTime> {
    value
        .as_deref()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|millis| UNIX_EPOCH + Duration::from_millis(millis))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{gmail_message, ok_json, scripted_client};
    use super::*;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use bifrost_net::test_support::Canned;
    use bifrost_types::BodyPart;

    async fn hydrate_with(
        answers: Vec<Canned>,
        message: &GmailMessage,
        projection: HydrationProjection,
    ) -> (Result<Message, AccountError>, Vec<String>) {
        let (client, script) = scripted_client(answers);
        let context = error::GmailErrorContext::hydrate_message(message.id.clone());
        let result = message_from_gmail(&client, &[], message, projection, &context).await;
        let fetched = script
            .requests()
            .iter()
            .map(|request| {
                let url = request.url.to_string();
                url.rsplit('/').next().unwrap_or_default().to_owned()
            })
            .collect();
        (result, fetched)
    }

    /// A message that needs no request of its own.
    async fn hydrate(
        message: &GmailMessage,
        projection: HydrationProjection,
    ) -> Result<Message, AccountError> {
        let (result, fetched) = hydrate_with(Vec::new(), message, projection).await;
        assert!(fetched.is_empty(), "{fetched:?}");
        result
    }

    fn part(mime: &str, body: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"mimeType": mime, "body": body})
    }

    fn external(id: &str) -> serde_json::Value {
        serde_json::json!({"attachmentId": id, "size": 4})
    }

    fn image(id: &str) -> serde_json::Value {
        serde_json::json!({
            "mimeType": "image/png", "filename": format!("{id}.png"), "body": external(id),
            "headers": [
                {"name": "Content-ID", "value": format!("<{id}>")},
                {"name": "Content-Type", "value": format!("image/png; name={id}.png")}
            ]
        })
    }

    fn multipart(subtype: &str, parts: &[serde_json::Value]) -> serde_json::Value {
        serde_json::json!({"mimeType": format!("multipart/{subtype}"), "parts": parts})
    }

    fn message(payload: serde_json::Value) -> GmailMessage {
        gmail_message(serde_json::json!({"id": "m1", "threadId": "t1", "payload": payload}))
    }

    fn answer(text: &str) -> Canned {
        let data = URL_SAFE_NO_PAD.encode(text);
        ok_json(
            serde_json::json!({"data": data})
                .to_string()
                .leak()
                .as_bytes(),
        )
    }

    fn refusal(status: u16) -> Canned {
        Canned::Response {
            status: http::StatusCode::from_u16(status).unwrap(),
            headers: http::header::HeaderMap::new(),
            body: bytes::Bytes::from_static(br#"{"error":{"message":"no"}}"#),
        }
    }

    fn names(message: &Message) -> Vec<(&str, bool)> {
        message
            .attachments
            .iter()
            .map(|file| (file.filename.as_deref().unwrap_or_default(), file.inline))
            .collect()
    }

    /// Outlook shows a long mail whole, with the picture in its place.
    #[tokio::test]
    async fn text_behind_an_attachment_id_is_fetched_and_selected() {
        let old = multipart(
            "related",
            &[part("text/html", external("old")), image("one")],
        );
        let new = multipart(
            "related",
            &[part("text/html", external("new")), image("two")],
        );
        let plain = part("text/plain", external("plain"));
        let message = message(multipart("alternative", &[plain, old, new]));
        for projection in [
            HydrationProjection::Full,
            HydrationProjection::FullWithBlobs,
        ] {
            let html = "<img src=cid:two>";
            let answers = vec![answer("plain"), answer(html)];
            let (mail, fetched) = hydrate_with(answers, &message, projection).await;
            let mail = mail.unwrap();
            assert_eq!(fetched, ["plain", "new"]);
            assert_eq!(mail.body_text.as_deref(), Some("plain"));
            assert_eq!(mail.body_html, Some(vec![BodyPart::Html(html.into())]));
            assert_eq!(names(&mail), [("two.png", true)]);
            assert!(matches!(
                mail.attachments[0].source,
                AttachmentSource::Blob(_)
            ));
            assert!(!mail.incomplete);
        }
    }

    #[tokio::test]
    async fn text_that_cannot_be_fetched_gives_way_to_an_older_version() {
        let message = message(multipart(
            "alternative",
            &[
                part("text/html", external("old")),
                part("text/html", external("new")),
            ],
        ));
        for lost in [
            refusal(404),
            refusal(400),
            ok_json(br#"{"data":"!!!"}"#),
            ok_json(br#"{"data":""}"#),
            ok_json(b"{}"),
        ] {
            let answers = vec![lost, answer("old")];
            let (mail, fetched) = hydrate_with(answers, &message, HydrationProjection::Full).await;
            let mail = mail.unwrap();
            assert_eq!(fetched, ["new", "old"]);
            assert_eq!(mail.body_html, Some(vec![BodyPart::Html("old".into())]));
            assert!(mail.incomplete);
        }
    }

    /// The footer alone would pass for the message, and the rest of the version it
    /// is in is not needed.
    #[tokio::test]
    async fn a_version_with_a_lost_part_gives_way_as_a_whole() {
        let page = multipart(
            "mixed",
            &[
                part("text/html", external("page")),
                part("text/html", external("footer")),
            ],
        );
        let version = |body| multipart("alternative", &[part("text/plain", body), page.clone()]);
        let original = version(external("plain"));
        let notice = part("text/html", serde_json::json!({"data": "aGk"}));
        for (payload, asked, html) in [
            (
                version(serde_json::json!({"data": "aGk"})),
                vec!["page"],
                None,
            ),
            // Nobody asks for the plain text until the HTML is lost.
            (
                multipart("mixed", &[notice, original]),
                vec!["page", "plain"],
                Some(vec![
                    BodyPart::Html("hi".into()),
                    BodyPart::Plain("hi".into()),
                ]),
            ),
        ] {
            let whole = html.is_none();
            let answers = vec![refusal(404), answer("hi")];
            let (mail, fetched) =
                hydrate_with(answers, &message(payload), HydrationProjection::Full).await;
            let mail = mail.unwrap();
            assert_eq!(fetched, asked);
            assert_eq!(mail.body_text.as_deref(), whole.then_some("hi"));
            assert_eq!(mail.body_html, html);
            assert!(mail.incomplete);
        }
    }

    /// A partial message would look final, and a retry brings all of it.
    #[tokio::test]
    async fn a_passing_failure_to_fetch_text_fails_the_read() {
        let message = message(multipart(
            "alternative",
            &[
                part("text/plain", serde_json::json!({"data": "aGk"})),
                part("text/html", external("new")),
            ],
        ));
        for status in [401, 503] {
            let answers = vec![refusal(status), refusal(status)];
            let (mail, _) = hydrate_with(answers, &message, HydrationProjection::Full).await;
            assert!(mail.is_err(), "{status}");
        }
    }

    /// An invitation is a file here, not text that is missing.
    #[tokio::test]
    async fn an_external_part_that_is_not_text_of_the_message_is_listed_unfetched() {
        let message = message(multipart(
            "mixed",
            &[
                part("text/plain", serde_json::json!({"data": "aGk"})),
                part("text/calendar", external("invite")),
            ],
        ));
        let mail = hydrate(&message, HydrationProjection::Full).await.unwrap();
        assert_eq!(mail.attachments.len(), 1);
        assert!(!mail.incomplete);
    }

    #[tokio::test]
    async fn a_forwarded_message_is_one_file() {
        let forward = |body: serde_json::Value| {
            let inside = multipart(
                "mixed",
                &[
                    part("text/plain", serde_json::json!({"data": "aGk"})),
                    image("report"),
                ],
            );
            message(multipart(
                "alternative",
                &[
                    serde_json::json!({
                        "mimeType": "message/rfc822", "filename": "mail.eml",
                        "headers": [
                            {"name": "Content-Type", "value": "message/rfc822; name=mail.eml"}
                        ],
                        "body": body, "parts": [inside]
                    }),
                    part("text/html", serde_json::json!({"data": "aGk"})),
                ],
            ))
        };
        let whole = forward(external("forward"));
        let mail = hydrate(&whole, HydrationProjection::Full).await.unwrap();
        assert_eq!(names(&mail), [("mail.eml", false)]);
        assert!(!mail.incomplete);

        // Without the forward itself, the user still gets to what is inside,
        // but not as text of this message.
        let damaged = forward(serde_json::json!({"size": 0}));
        let mail = hydrate(&damaged, HydrationProjection::Full).await.unwrap();
        assert_eq!(mail.body_text, None);
        assert_eq!(names(&mail), [("", false), ("report.png", false)]);
        assert!(mail.incomplete);

        let root = message(serde_json::json!({
            "mimeType": "message/rfc822", "body": {"size": 0},
            "parts": [part("text/plain", serde_json::json!({"data": "aGk"}))]
        }));
        let mail = hydrate(&root, HydrationProjection::Full).await.unwrap();
        assert_eq!(mail.body_text, None);
        assert_eq!(mail.attachments.len(), 1);
        assert!(mail.incomplete);
    }

    #[tokio::test]
    async fn a_multipart_gmail_did_not_read_stays_as_a_file() {
        for body in [external("parts"), serde_json::json!({"data": "aGk"})] {
            let message = message(multipart(
                "alternative",
                &[
                    part("multipart/mixed", body),
                    part("text/html", serde_json::json!({"data": "aGk"})),
                ],
            ));
            let mail = hydrate(&message, HydrationProjection::Full).await.unwrap();
            assert_eq!(mail.attachments.len(), 1);
            assert!(mail.incomplete);
        }
        for (size, incomplete) in [(0, false), (42, true)] {
            let message = message(part("multipart/mixed", serde_json::json!({"size": size})));
            let mail = hydrate(&message, HydrationProjection::Full).await.unwrap();
            assert_eq!(mail.incomplete, incomplete);
        }
    }

    /// The type Gmail states decides, and the header adds the charset.
    #[tokio::test]
    async fn a_malformed_content_type_makes_no_file_part_of_the_text() {
        let message = message(multipart(
            "mixed",
            &[
                serde_json::json!({
                    "mimeType": "application/pdf", "body": external("pdf"),
                    "headers": [{"name": "Content-Type", "value": "pdf"}]
                }),
                serde_json::json!({
                    "mimeType": "", "body": {"data": URL_SAFE_NO_PAD.encode(b"caf\xe9")},
                    "headers": [{"name": "Content-Type", "value": "text/html; charset=iso-8859-1"}]
                }),
            ],
        ));
        let mail = hydrate(&message, HydrationProjection::Full).await.unwrap();
        assert_eq!(
            mail.body_html,
            Some(vec![BodyPart::Html("caf\u{e9}".into())])
        );
        assert_eq!(
            mail.attachments[0].content_type.as_deref(),
            Some("application/pdf")
        );
        assert!(!mail.incomplete);
    }

    /// A draft edit reads the name from the raw message, and has to take the same
    /// parts for files as the user saw.
    #[tokio::test]
    async fn a_part_named_only_in_its_header_is_a_file() {
        let message = message(multipart(
            "mixed",
            &[
                part("text/plain", serde_json::json!({"data": "aGk"})),
                serde_json::json!({
                    "mimeType": "text/plain", "filename": "", "body": {"data": "aGk"},
                    "headers": [{"name": "Content-Type", "value": "text/plain; name=terms.txt"}]
                }),
            ],
        ));
        let mail = hydrate(&message, HydrationProjection::Full).await.unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("hi"));
        assert_eq!(names(&mail), [("terms.txt", false)]);
    }

    /// A name that only Gmail knows never decides what is a file. A draft edit,
    /// which reads the raw message, would take the text for the body.
    #[tokio::test]
    async fn the_name_comes_from_the_header_and_is_safe_to_join() {
        let pdf = |gmail: &str, disposition: &str| {
            serde_json::json!({
                "mimeType": "application/pdf", "filename": gmail, "body": external("pdf"),
                "headers": [{"name": "Content-Disposition", "value": disposition}]
            })
        };
        let parts = [
            serde_json::json!({
                "mimeType": "text/plain", "filename": "notes.txt", "body": {"data": "aGk"}
            }),
            pdf("x.pdf", "attachment; filename=\"../a\\\\b.pdf\""),
            pdf("../c\u{7}.pdf", "attachment"),
        ];
        let mut message = message(multipart("mixed", &parts));
        let mail = hydrate(&message, HydrationProjection::Full).await.unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("hi"));
        assert_eq!(names(&mail), [("..ab.pdf", false), ("..c.pdf", false)]);

        message.label_ids.push("DRAFT".into());
        let mail = hydrate(&message, HydrationProjection::Full).await.unwrap();
        assert_eq!(names(&mail), [("..ab.pdf", false), ("", false)]);
    }

    /// An empty Content-ID names nothing, so this is a file and not a picture of
    /// the version it stands beside.
    #[tokio::test]
    async fn a_named_file_with_an_empty_content_id_survives_an_alternative() {
        let mut file = image("report");
        file["headers"][0]["value"] = "< >".into();
        let html = part("text/html", serde_json::json!({"data": "aGk"}));
        let message = message(multipart("alternative", &[file, html]));
        let mail = hydrate(&message, HydrationProjection::Full).await.unwrap();
        assert_eq!(names(&mail), [("report.png", false)]);
    }

    #[tokio::test]
    async fn hydrate_preserves_inventory_label_memberships() {
        let message = gmail_message(serde_json::json!({
            "id": "m1", "threadId": "t1",
            "labelIds": ["INBOX", "Label_Ab", "Label_aB"]
        }));
        let inventory = super::super::super::inventory::inventory_entry_from_message(&message, &[]);
        for projection in [
            HydrationProjection::Headers,
            HydrationProjection::Preview(8),
            HydrationProjection::Full,
            HydrationProjection::FullWithBlobs,
        ] {
            let hydrated = hydrate(&message, projection).await.unwrap();
            assert_eq!(hydrated.memberships, inventory.memberships);
            assert_eq!(
                hydrated.memberships,
                vec![
                    MembershipScope::Label(LabelId("INBOX".into())),
                    MembershipScope::Label(LabelId("Label_Ab".into())),
                    MembershipScope::Label(LabelId("Label_aB".into())),
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_preview_limit_counts_bytes() {
        let message = gmail_message(serde_json::json!({
            "id": "m1", "threadId": "t1", "snippet": "St\u{e6}rt"
        }));
        for (limit, text) in [(0, ""), (3, "St"), (4, "St\u{e6}"), (99, "St\u{e6}rt")] {
            let mail = hydrate(&message, HydrationProjection::Preview(limit))
                .await
                .unwrap();
            assert_eq!(mail.body_text.as_deref(), Some(text));
        }
    }

    #[tokio::test]
    async fn hydrate_repeated_address_headers_preserves_siblings_and_marks_loss() {
        let message = gmail_message(serde_json::json!({
            "id": "m1", "threadId": "t1",
            "payload": {"mimeType": "text/plain", "headers": [
                {"name": "To", "value": "first@example.com"},
                {"name": "tO", "value": "second@example.com, invalid"},
                {"name": "Cc", "value": "cc@example.com"},
                {"name": "Cc", "value": "other@example.com"}
            ]}
        }));
        let hydrated = hydrate(&message, HydrationProjection::Headers)
            .await
            .unwrap();
        assert_eq!(hydrated.to.len(), 2);
        assert_eq!(hydrated.to[0].address, "first@example.com");
        assert_eq!(hydrated.to[1].address, "second@example.com");
        assert_eq!(hydrated.cc.len(), 2);
        assert!(hydrated.incomplete);
    }

    #[tokio::test]
    async fn hydrate_decodes_declared_charset_without_transfer_decoding_twice() {
        let message = gmail_message(serde_json::json!({
            "id": "m1", "threadId": "t1",
            "payload": {
                "mimeType": "text/plain",
                "headers": [
                    {"name": "Content-Type", "value": "text/plain; charset=iso-8859-1"},
                    {"name": "Content-Transfer-Encoding", "value": "quoted-printable"}
                ],
                "body": {"data": URL_SAFE_NO_PAD.encode(b"caf\xe9 =E9"), "size": 8}
            }
        }));
        let hydrated = hydrate(&message, HydrationProjection::Full).await.unwrap();
        assert_eq!(hydrated.body_text.as_deref(), Some("caf\u{e9} =E9"));
        assert!(!hydrated.incomplete);
    }

    #[tokio::test]
    async fn hydrate_explicitly_empty_body_is_complete() {
        let message = gmail_message(serde_json::json!({
            "id": "m1", "threadId": "t1",
            "payload": {"mimeType": "text/plain", "body": {"size": 0}}
        }));
        let hydrated = hydrate(&message, HydrationProjection::Full).await.unwrap();
        assert!(!hydrated.incomplete);
    }

    #[tokio::test]
    async fn hydrate_missing_or_invalid_body_is_incomplete() {
        for body in [
            serde_json::json!({}),
            serde_json::json!({"size": 42}),
            serde_json::json!({"data": "", "size": 42}),
            serde_json::json!({"data": "!!!", "size": 42}),
        ] {
            let message = gmail_message(serde_json::json!({
                "id": "m1", "threadId": "t1",
                "payload": {"mimeType": "text/plain", "body": body}
            }));
            let hydrated = hydrate(&message, HydrationProjection::Full).await.unwrap();
            assert!(hydrated.incomplete);
        }
    }

    #[tokio::test]
    async fn hydrate_selects_last_alternative_and_skips_text_attachments() {
        let message = gmail_message(serde_json::json!({
            "id": "m1", "threadId": "t1",
            "payload": {"mimeType": "multipart/alternative", "parts": [
                {"mimeType": "text/plain", "filename": "a.txt",
                 "headers": [{"name": "Content-Disposition", "value": "attachment; filename=a.txt"}],
                 "body": {"data": URL_SAFE_NO_PAD.encode(b"attachment")}},
                {"mimeType": "text/plain", "body": {"data": URL_SAFE_NO_PAD.encode(b"old")}},
                {"mimeType": "text/plain", "body": {"data": URL_SAFE_NO_PAD.encode(b"new")}}
            ]}
        }));
        let hydrated = hydrate(&message, HydrationProjection::Full).await.unwrap();
        assert_eq!(hydrated.body_text.as_deref(), Some("new"));
    }

    #[tokio::test]
    async fn gmail_embedded_files_follow_the_projection() {
        use bifrost_types::AttachmentSource;
        let message = gmail_message(serde_json::json!({
            "id": "m1", "threadId": "t1",
            "payload": {"mimeType":"multipart/mixed","parts":[
                {"mimeType":"text/plain","body":{"data":"aGk"}},
                {"mimeType":"text/plain","body":{"data":"bW9yZQ"}},
                {"mimeType":"application/pdf","filename":"a.pdf","body":{"attachmentId":"att"}},
                {"mimeType":"application/pdf","filename":"a.pdf","body":{"data":"cGRm"}},
                {"mimeType":"text/plain","filename":"empty.txt","body":{"size":0},
                 "headers": [{"name": "Content-Disposition", "value": "attachment; filename=empty.txt"}]}
            ]}
        }));
        for projection in [
            HydrationProjection::Full,
            HydrationProjection::FullWithBlobs,
        ] {
            let mail = hydrate(&message, projection).await.unwrap();
            assert_eq!(mail.body_text.as_deref(), Some("hi\nmore"));
            assert_eq!(mail.attachments.len(), 3);
            let mut files = mail
                .attachments
                .iter()
                .filter(|a| !matches!(a.source, AttachmentSource::Blob(_)));
            for expected in [b"pdf".as_slice(), b""] {
                let file = files.next().unwrap();
                assert_eq!(file.size, Some(expected.len() as u64));
                if matches!(projection, HydrationProjection::Full) {
                    assert!(matches!(file.source, AttachmentSource::None));
                } else {
                    assert!(
                        matches!(&file.source, AttachmentSource::Inline(bytes) if bytes == expected)
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn hydrate_full_reports_attachment_metadata_without_bytes() {
        let message = gmail_message(serde_json::json!({
            "id": "m1",
            "threadId": "t1",
            "payload": {
                "mimeType": "multipart/mixed",
                "headers": [],
                "parts": [{
                    "mimeType": "image/png",
                    "filename": "chart.png",
                    "headers": [
                        { "name": "Content-ID", "value": "<chart-image>" },
                        { "name": "Content-Disposition", "value": "inline; filename=chart.png" }
                    ],
                    "body": { "attachmentId": "att-1", "size": 42 }
                }]
            }
        }));

        let hydrated = hydrate(&message, HydrationProjection::Full)
            .await
            .expect("full hydration maps the parsed Gmail payload");

        assert_eq!(hydrated.attachments.len(), 1);
        let attachment = &hydrated.attachments[0];
        assert_eq!(attachment.filename.as_deref(), Some("chart.png"));
        assert_eq!(attachment.content_type.as_deref(), Some("image/png"));
        assert_eq!(attachment.content_id.as_deref(), Some("chart-image"));
        assert!(attachment.inline);
        assert_eq!(attachment.size, Some(42));
        assert!(!attachment.damaged);
        assert!(matches!(
            &attachment.source,
            bifrost_types::AttachmentSource::Blob(_)
        ));
    }

    #[tokio::test]
    async fn message_hydration_remains_lenient_for_rejected_addresses() {
        let message = gmail_message(serde_json::json!({
            "id": "message-1", "threadId": "thread-1",
            "payload": {"mimeType": "text/plain", "headers": [
                {"name": "To", "value": "kept@example.test, rejected-item"}
            ]}
        }));

        let hydrated = hydrate(&message, HydrationProjection::Headers)
            .await
            .expect("ordinary message hydration keeps its tolerant behavior");

        assert_eq!(hydrated.to.len(), 1);
        assert_eq!(hydrated.to[0].address, "kept@example.test");
    }
}
