use crate::account::foreign::{encode_foreign, encode_message_id, encode_public_item_id};
use crate::account::pim::hydrate::{
    ews_read_folder, importance_from_graph, message_from_ews_item, message_from_value,
    message_hydrate,
};
use crate::account::{GraphAccount, PushMode};
use crate::client::GraphClient;
use bifrost_types::{
    AccountOperation, AttachmentSource, CursorScope, FolderId, HydrationProjection, Importance,
    MembershipScope, ObjectId, ObjectType,
};
use bytes::Bytes;
use serde_json::json;

#[test]
fn hydration_treats_an_invalid_conversation_id_as_no_thread() {
    for conversation in ["", "other@example.com\u{1f}thread", "folder\u{1e}thread"] {
        let value = json!({"id": "message", "conversationId": conversation});
        for owner in [None, Some("shared@example.com")] {
            let message = message_from_value(&value, HydrationProjection::Headers, owner).unwrap();
            assert_eq!(message.thread_id, None, "{conversation:?}, {owner:?}");
        }
    }
}

#[test]
fn typed_hydration_omits_unrouteable_parent_membership() {
    for parent in ["other@example.com\u{1f}inbox", "public\u{1e}inbox"] {
        let value = json!({"id": "message", "parentFolderId": parent, "subject": "Readable"});
        for owner in [None, Some("shared@example.com")] {
            let message = message_from_value(&value, HydrationProjection::Headers, owner).unwrap();
            assert!(message.memberships.is_empty(), "{parent:?}, {owner:?}");
            assert_eq!(message.subject.as_deref(), Some("Readable"));
        }
    }
}

#[tokio::test]
async fn by_id_hydration_rejects_an_unrelated_body_and_validator() {
    let client = GraphClient::new("token");
    client.script_rest([
        crate::client::ScriptedRestResponse::json(
            http::StatusCode::OK,
            json!({"id": "requested", "changeKey": "original"}),
        ),
        crate::client::ScriptedRestResponse::json(
            http::StatusCode::OK,
            json!({"id": "unrelated", "changeKey": "wrong"}),
        ),
    ]);
    let account = GraphAccount::new_for_tests(client, PushMode::GraphSubscriptions);
    let id = ObjectId("requested".into());
    let message = message_hydrate(account.clone(), id.clone(), HydrationProjection::Headers)
        .await
        .expect("matching response");
    assert_eq!(message.id, id);
    account
        .etag_index
        .lock()
        .get(&id.0)
        .expect("cached validator");

    let error = message_hydrate(account.clone(), id.clone(), HydrationProjection::Headers)
        .await
        .expect_err("mismatched response");
    assert_eq!(
        error.kind(),
        &bifrost_types::AccountErrorKind::Protocol(
            bifrost_types::ProtocolErrorKind::ContractViolation,
        ),
    );
    assert_eq!(
        error.scope(),
        Some(&bifrost_types::ErrorScope::Message { id: id.clone() }),
    );
    // Neither the unrelated validator nor the one the read was to replace.
    assert_eq!(account.etag_index.lock().get(&id.0), None);
}

fn ews_item() -> crate::ews::EwsItem {
    crate::ews::EwsItem {
        parent_folder_id: None,
        wire_kind: "Message".to_string(),
        item_id: "notice-1".to_string(),
        change_key: Some("CK1".to_string()),
        subject: Some("Notice".to_string()),
        sender_email: Some("poster@contoso.com".to_string()),
        sender_name: Some("Poster".to_string()),
        received_at: Some("2026-01-02T03:04:05Z".to_string()),
        body_html: Some("<p>preview text</p>".to_string()),
        is_read: crate::ews::Observed::Value(true),
        flag_status: crate::ews::Observed::Absent,
        categories: crate::ews::Observed::Absent,
        threading: Default::default(),
        item_class: "IPM.Note".to_string(),
        to_recipients: vec![crate::ews::EwsRecipient {
            email: Some("reader@contoso.com".to_string()),
            name: Some("Reader".to_string()),
        }],
        cc_recipients: Vec::new(),
        bcc_recipients: Vec::new(),
        reply_to: Vec::new(),
        attachments: Vec::new(),
    }
}

#[test]
fn public_folder_reply_threading_reaches_both_projections() {
    let folder = FolderId("public".into());
    let row = r#"<t:PostItem>
<t:ItemId Id="reply"/>
<t:ItemClass>IPM.Post</t:ItemClass>
<t:ExtendedProperty><t:ExtendedFieldURI PropertyTag="0x1035" PropertyType="String"/>
<t:Value>&lt;reply@example.test&gt;</t:Value></t:ExtendedProperty>
<t:ExtendedProperty><t:ExtendedFieldURI PropertyTag="0x1042" PropertyType="String"/>
<t:Value>&lt;parent@example.test&gt;</t:Value></t:ExtendedProperty>
<t:ExtendedProperty><t:ExtendedFieldURI PropertyTag="0x1039" PropertyType="String"/>
<t:Value>&lt;root@example.test&gt;
 &lt;parent@example.test&gt;</t:Value></t:ExtendedProperty>
<t:Attachments><t:ItemAttachment><t:Message>
<t:ExtendedProperty><t:ExtendedFieldURI PropertyTag="0x1042" PropertyType="String"/>
<t:Value>&lt;unrelated@example.test&gt;</t:Value></t:ExtendedProperty>
</t:Message></t:ItemAttachment></t:Attachments>
</t:PostItem>"#;

    let found = crate::ews::parse_find_items_response(&format!(
        r#"<m:RootFolder TotalItemsInView="1" IncludesLastItemInRange="true"><t:Items>{row}</t:Items></m:RootFolder>"#
    ))
    .expect("FindItem parses");
    let entry = crate::account::public_folder::item_to_inventory_entry(
        &found.items[0],
        &folder,
        "public@example.test",
    );
    assert_eq!(entry.message_id.as_deref(), Some("<reply@example.test>"));
    assert_eq!(entry.in_reply_to.as_deref(), Some("<parent@example.test>"));
    assert_eq!(
        entry.references,
        ["<root@example.test>", "<parent@example.test>"]
    );

    let item = crate::ews::parse_get_item_response(&format!("<m:Items>{row}</m:Items>"))
        .expect("GetItem parses");
    let message = message_from_ews_item(entry.id, &item, &folder, HydrationProjection::Headers);
    assert_eq!(message.in_reply_to, entry.in_reply_to);
    assert_eq!(message.references, entry.references);
}

// The single-id hydration door must reach the EWS arm for a public
// item. Before this, `message_hydrate` fell through to
// `/me/messages/{native}` and the server answered
// `ErrorItemNotFound` naming the BARE item id, even though the stored
// id was folder-qualified all along.
#[test]
fn public_item_id_selects_the_ews_read_arm() {
    let folder = FolderId("AAMkPF=".to_string());
    let public = encode_public_item_id(&folder, "notice-1");
    assert_eq!(ews_read_folder(&public), Some(folder));
}

/// The single-id door builds the SAME class-conditional `GetItem` body the
/// batch door builds. Pinned separately because the two doors have diverged
/// before (the batch arm routed public ids to EWS while `message_hydrate`
/// still sent them to `/me/messages/{native}`), and a message-shaped request
/// for a contact is answered `ErrorInvalidPropertyRequest`.
#[tokio::test]
async fn nc2a_single_id_hydration_refuses_returned_contact_after_mail_cache_hit() {
    use bifrost_net::test_support::{Canned, ScriptedDispatch, scripted_account};
    use bifrost_net::{NetConfig, RetryPolicy, StaticTokenSource, TokenSource};
    use std::sync::Arc;

    let response = r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Body>
    <m:GetItemResponse xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                       xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ResponseMessages>
        <m:GetItemResponseMessage ResponseClass="Success">
          <m:ResponseCode>NoError</m:ResponseCode>
          <m:Items>
            <t:Contact>
              <t:ItemId Id="notice-1" ChangeKey="CK1"/>
              <t:ItemClass>IPM.Contact</t:ItemClass>
            </t:Contact>
          </m:Items>
        </m:GetItemResponseMessage>
      </m:ResponseMessages>
    </m:GetItemResponse>
  </s:Body>
</s:Envelope>"#;
    let script = ScriptedDispatch::new([Canned::Response {
        status: http::StatusCode::OK,
        headers: http::header::HeaderMap::new(),
        body: Bytes::from(response),
    }]);
    let token_source: Arc<dyn TokenSource> = Arc::new(StaticTokenSource::new("token", None));
    let net = scripted_account(
        &script,
        NetConfig::default(),
        Vec::new(),
        Arc::clone(&token_source),
        RetryPolicy::disabled(),
    );
    let client =
        GraphClient::with_account_net(net, "https://graph.contoso.test/v1.0", token_source);
    let account = GraphAccount::new_for_tests(client, PushMode::EwsStreaming);
    let folder = FolderId("AAMkPF=".to_string());
    account
        .seed_public_folder_meta_for_tests(
            folder.clone(),
            crate::account::cursor::PublicFolderRouting {
                anchor_mailbox: "content@contoso.com".to_string(),
                public_folder_mailbox: Some("pf@contoso.com".to_string()),
            },
            crate::account::public_folder::PublicFolderMeta {
                // A MAIL folder, so only the per-item class recorded by the
                // inventory walk can make this request class-safe.
                display_name: "Notices".to_string(),
                folder_class: Some("IPF.Note".to_string()),
                parent: None,
                effective_rights: crate::ews::EwsEffectiveRights::default(),
            },
        )
        .await;
    let mut item = ews_item();
    item.item_class = "IPM.Note".to_string();
    account
        .public_folders
        .record_public_item_classes(&folder, &[item])
        .await;

    let id = encode_public_item_id(&folder, "notice-1");
    let error = message_hydrate(account, id.clone(), HydrationProjection::Full)
        .await
        .expect_err("non-mail is refused");
    assert!(matches!(
        error.kind(),
        bifrost_types::AccountErrorKind::Unsupported(AccountOperation::HydrateMessage)
    ));

    let requests = script.requests();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8(
        requests[0]
            .body
            .clone()
            .expect("GetItem carries a body")
            .to_vec(),
    )
    .expect("utf8 SOAP");
    assert!(
        body.contains("message:"),
        "cached mail shape was used: {body}"
    );
}

/// Both doors wrap a `GetItem` answer in the id the caller asked for, so an
/// answer naming a different native item must be refused at the EWS read,
/// not projected under the requested id.
#[tokio::test]
async fn get_item_answering_a_different_item_is_refused() {
    use bifrost_net::test_support::{Canned, ScriptedDispatch, scripted_account};
    use bifrost_net::{NetConfig, RetryPolicy, StaticTokenSource, TokenSource};
    use std::sync::Arc;

    let response = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
<m:GetItemResponse xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:ResponseMessages>
<m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode>
<m:Items><t:Message><t:ItemId Id="someone-else" ChangeKey="CK1"/>
<t:ItemClass>IPM.Note</t:ItemClass><t:IsRead>true</t:IsRead></t:Message></m:Items>
</m:GetItemResponseMessage></m:ResponseMessages></m:GetItemResponse></s:Body></s:Envelope>"#;
    let script = ScriptedDispatch::new([Canned::Response {
        status: http::StatusCode::OK,
        headers: http::header::HeaderMap::new(),
        body: Bytes::from(response),
    }]);
    let token_source: Arc<dyn TokenSource> = Arc::new(StaticTokenSource::new("token", None));
    let net = scripted_account(
        &script,
        NetConfig::default(),
        Vec::new(),
        Arc::clone(&token_source),
        RetryPolicy::disabled(),
    );
    let client =
        GraphClient::with_account_net(net, "https://graph.contoso.test/v1.0", token_source);
    let account = GraphAccount::new_for_tests(client, PushMode::EwsStreaming);
    let folder = FolderId("AAMkPF=".to_string());
    account
        .seed_public_folder_for_tests(
            folder.clone(),
            crate::account::cursor::PublicFolderRouting {
                anchor_mailbox: "content@contoso.com".to_string(),
                public_folder_mailbox: Some("pf@contoso.com".to_string()),
            },
        )
        .await;

    let id = encode_public_item_id(&folder, "notice-1");
    let error = message_hydrate(account, id, HydrationProjection::Headers)
        .await
        .expect_err("a different item is not the requested one");
    assert!(
        matches!(error.kind(), bifrost_types::AccountErrorKind::Protocol(_)),
        "{error:?}"
    );
}

/// A `GetItem` answer that holds `item`, the whole element.
fn get_item_answer(item: &str) -> String {
    format!(
        r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
<m:GetItemResponse xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:ResponseMessages>
<m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode>
<m:Items>{item}</m:Items></m:GetItemResponseMessage></m:ResponseMessages>
</m:GetItemResponse></s:Body></s:Envelope>"#
    )
}

/// A read of the public item `a`, whose class the last walk saw as `seen`.
/// Returns what two reads in a row gave, and the requests they sent.
async fn read_public_item(
    seen: Option<&str>,
    answers: &[String],
) -> (
    [Result<bifrost_types::Message, bifrost_types::AccountError>; 2],
    Vec<String>,
) {
    let (account, script) = scripted_account_of(
        answers.iter().map(|answer| Bytes::from(answer.clone())),
        "text/xml",
    );
    let folder = FolderId("AAMkPF=".to_string());
    account
        .seed_public_folder_for_tests(
            folder.clone(),
            crate::account::cursor::PublicFolderRouting {
                anchor_mailbox: "content@contoso.com".to_string(),
                public_folder_mailbox: None,
            },
        )
        .await;
    if let Some(class) = seen {
        let mut item = ews_item();
        item.item_id = "a".to_string();
        item.item_class = class.to_string();
        account
            .public_folders
            .record_public_item_classes(&folder, &[item])
            .await;
    }
    let id = encode_public_item_id(&folder, "a");
    let projection = HydrationProjection::Preview(12);
    let first = message_hydrate(account.clone(), id.clone(), projection).await;
    let second = message_hydrate(account, id, projection).await;
    let requests = script
        .requests()
        .into_iter()
        .map(|request| String::from_utf8(request.body.expect("SOAP").to_vec()).expect("utf8"))
        .collect();
    ([first, second], requests)
}

const PUBLIC_MAIL: &str = r#"<t:Message><t:ItemId Id="a"/><t:ItemClass>IPM.Note</t:ItemClass>
<t:Body BodyType="HTML">&lt;style&gt;p {}&lt;/style&gt;&lt;p&gt;Lunch &amp;amp; caf&#233; today&lt;/p&gt;</t:Body>
<t:From><t:Mailbox><t:EmailAddress>robot@contoso.com</t:EmailAddress></t:Mailbox></t:From>
<t:BccRecipients><t:Mailbox><t:EmailAddress>list@contoso.com</t:EmailAddress></t:Mailbox></t:BccRecipients>
<t:ReplyTo><t:Mailbox><t:Name>Payroll</t:Name><t:EmailAddress>payroll@contoso.com</t:EmailAddress></t:Mailbox></t:ReplyTo>
</t:Message>"#;
/// The same mail as an answer that was not asked for recipients.
const BARE_MAIL: &str =
    r#"<t:Message><t:ItemId Id="a"/><t:ItemClass>IPM.Note</t:ItemClass></t:Message>"#;
const BARE_POST: &str =
    r#"<t:PostItem><t:ItemId Id="a"/><t:ItemClass>IPM.Post</t:ItemClass></t:PostItem>"#;

/// What was asked for decides what an empty list means, so mail has to be
/// read as mail whatever the cache holds, and is known afterwards.
#[tokio::test]
async fn a_public_mail_shows_its_start_and_where_replies_go() {
    let mail = get_item_answer(PUBLIC_MAIL);
    let bare = get_item_answer(BARE_MAIL);
    let refused = get_item_answer("")
        .replace("Success", "Error")
        .replace("NoError", "ErrorInvalidPropertyRequest");
    for (seen, before) in [
        (Some("IPM.Note"), vec![]),
        (None, vec![bare.clone()]),
        (Some("IPM.Contact"), vec![bare.clone()]),
        (Some("IPM.Post"), vec![bare.clone(), bare.clone()]),
        (Some("IPM.Post"), vec![refused, bare]),
    ] {
        let extra = before.len();
        let answers = [before, vec![mail.clone(), mail.clone()]].concat();
        let (read, requests) = read_public_item(seen, &answers).await;
        assert_eq!(requests.len(), extra + 2, "{seen:?}");
        for request in &requests[extra..] {
            assert!(
                request.contains(r#"FieldURI="message:ReplyTo""#),
                "{seen:?}"
            );
            assert!(request.contains(r#"FieldURI="message:BccRecipients""#));
        }
        for message in read {
            let message = message.expect("mail hydrates");
            assert_eq!(
                message.body_text.as_deref(),
                Some("Lunch & caf"),
                "{seen:?}"
            );
            assert_eq!(message.body_html, None);
            assert_eq!(message.reply_to[0].address, "payroll@contoso.com");
            assert_eq!(message.bcc[0].address, "list@contoso.com");
            assert!(!message.incomplete);
        }
    }
}

#[tokio::test]
async fn a_public_post_is_never_asked_for_recipients() {
    let post = get_item_answer(BARE_POST);
    let (read, requests) = read_public_item(None, &vec![post; 3]).await;
    assert!(read.iter().all(Result::is_ok));
    assert_eq!(requests.len(), 3, "the second read knows the type");
    for request in requests {
        assert!(!request.contains("Recipients"), "{request}");
        assert!(!request.contains("message:ReplyTo"), "{request}");
    }
}

/// Exchange decides the type of an element, so a class that says otherwise
/// must not cost an extra read each time.
#[tokio::test]
async fn a_post_class_in_a_message_element_is_read_as_a_message() {
    let odd = get_item_answer(&BARE_MAIL.replace("IPM.Note", "IPM.Post"));
    let (read, requests) = read_public_item(None, &vec![odd; 3]).await;
    assert!(read.iter().all(Result::is_ok));
    assert_eq!(requests.len(), 3);
}

#[tokio::test]
async fn a_public_item_that_changes_its_type_during_the_read_is_a_conflict() {
    let answers = [BARE_POST, BARE_MAIL, BARE_POST, BARE_MAIL].map(get_item_answer);
    let (read, _) = read_public_item(None, &answers).await;
    for message in read {
        assert_eq!(
            message.expect_err("recipients were not asked for").kind(),
            &bifrost_types::AccountErrorKind::ConcurrencyConflict
        );
    }
}

#[test]
fn primary_and_foreign_ids_stay_on_the_rest_read_arm() {
    assert_eq!(ews_read_folder(&ObjectId("notice-1".to_string())), None);
    let foreign = encode_message_id(
        &CursorScope::FolderType {
            folder: encode_foreign("shared@contoso.com", "AAMkfolder"),
            ty: ObjectType::Email,
        },
        "AAMkmsg",
    );
    assert_eq!(ews_read_folder(&foreign), None);
}

#[test]
fn typed_hydration_preserves_inventory_folder_memberships() {
    let value = json!({ "id": "m1", "parentFolderId": "inbox" });
    for owner in [None, Some("shared@contoso.com")] {
        let folder = owner.map_or_else(
            || FolderId("inbox".into()),
            |owner| encode_foreign(owner, "inbox"),
        );
        let scope = CursorScope::FolderType {
            folder: folder.clone(),
            ty: ObjectType::Email,
        };
        let inventory = crate::account::inventory::inventory_entry_from_value(&scope, &value)
            .expect("mail inventory entry");
        let hydrated = message_from_value(&value, HydrationProjection::Headers, owner).unwrap();
        assert_eq!(hydrated.memberships, inventory.memberships);
        assert_eq!(hydrated.memberships, vec![MembershipScope::Folder(folder)]);
    }
}

// The EWS projection keeps the folder-qualified id the consumer
// stored, so a hydrated public item still round-trips back through
// the EWS arm on the next read.
#[test]
fn ews_item_projects_to_message_keyed_by_the_qualified_id() {
    let folder = FolderId("AAMkPF=".to_string());
    let id = encode_public_item_id(&folder, "notice-1");
    let message =
        message_from_ews_item(id.clone(), &ews_item(), &folder, HydrationProjection::Full);
    assert_eq!(message.id, id);
    assert_eq!(ews_read_folder(&message.id), Some(folder.clone()));
    assert_eq!(message.subject.as_deref(), Some("Notice"));
    assert_eq!(message.from.len(), 1);
    assert_eq!(message.from[0].address, "poster@contoso.com");
    assert_eq!(message.to[0].address, "reader@contoso.com");
    assert_eq!(
        message.body_html,
        Some(vec![bifrost_types::BodyPart::Html(
            "<p>preview text</p>".into()
        )])
    );
    assert_eq!(message.body_text, None, "an excerpt is not the text");
    assert_eq!(
        message.memberships,
        vec![MembershipScope::Folder(
            crate::account::foreign::public_folder_id(&folder.0),
        )]
    );
    assert!(message.flags.contains("\\seen"));
    assert!(message.date.is_some());
}

// The typed projection carries the same flag vocabulary as the bulk
// `FlagsOnly` door: it used to drop flag status and categories.
#[test]
fn ews_typed_message_carries_flagged_and_categories() {
    let folder = FolderId("AAMkPF=".to_string());
    let mut item = ews_item();
    item.flag_status = crate::ews::Observed::Value("Flagged".to_string());
    item.categories = crate::ews::Observed::Value(vec!["Work".to_string()]);
    let message = message_from_ews_item(
        encode_public_item_id(&folder, "notice-1"),
        &item,
        &folder,
        HydrationProjection::Headers,
    );
    assert!(message.flags.contains("\\flagged"));
    assert!(message.flags.contains("category:Work"));
}

#[test]
fn ews_headers_projection_drops_the_body() {
    let folder = FolderId("AAMkPF=".to_string());
    let message = message_from_ews_item(
        encode_public_item_id(&folder, "notice-1"),
        &ews_item(),
        &folder,
        HydrationProjection::Headers,
    );
    assert!(message.body_text.is_none());
    assert!(message.body_html.is_none());
}

#[test]
fn ews_full_hydration_reports_attachment_metadata_with_blob_source() {
    let folder = FolderId("AAMkPF=".to_string());
    let id = encode_public_item_id(&folder, "notice-1");
    let mut item = ews_item();
    item.attachments.push(crate::ews::EwsAttachment {
        attachment_id: "att-1".to_string(),
        name: Some("/notice.pdf".to_string()),
        content_type: Some("application/pdf".to_string()),
        size: Some(2048),
        is_inline: true,
        is_item: false,
    });

    let message = message_from_ews_item(id, &item, &folder, HydrationProjection::Full);
    assert_eq!(message.attachments.len(), 1);
    let attachment = &message.attachments[0];
    assert_eq!(attachment.filename.as_deref(), Some("notice.pdf"));
    assert_eq!(attachment.content_type.as_deref(), Some("application/pdf"));
    assert_eq!(attachment.content_id, None);
    assert!(attachment.inline);
    assert_eq!(attachment.size, Some(2048));
    assert!(matches!(&attachment.source, AttachmentSource::Blob(_)));
    assert!(!attachment.damaged);
}

#[test]
fn graph_full_hydration_reports_attachment_metadata_with_blob_source() {
    let value = json!({
        "id": "message-1",
        "attachments": [{
            "id": "attachment-1",
            "@odata.type": "#microsoft.graph.fileAttachment",
            "name": "..\\logo.png",
            "contentType": "image/png",
            "contentId": "logo@contoso.com",
            "isInline": true,
            "size": 512
        }]
    });

    for projection in [
        HydrationProjection::Full,
        HydrationProjection::FullWithBlobs,
    ] {
        let message = message_from_value(&value, projection, None).expect("message projects");
        assert_eq!(message.attachments.len(), 1);
        let attachment = &message.attachments[0];
        assert_eq!(attachment.filename.as_deref(), Some("..logo.png"));
        assert_eq!(attachment.content_type.as_deref(), Some("image/png"));
        assert_eq!(attachment.content_id.as_deref(), Some("logo@contoso.com"));
        assert!(attachment.inline);
        assert_eq!(attachment.size, Some(512));
        assert!(matches!(&attachment.source, AttachmentSource::Blob(_)));
        assert!(!attachment.damaged);
    }

    let headers =
        message_from_value(&value, HydrationProjection::Headers, None).expect("headers project");
    assert!(headers.attachments.is_empty());
}

#[test]
fn a_body_preview_never_passes_for_the_text_of_an_html_body() {
    let value = json!({
        "id": "message-1",
        "bodyPreview": "St\u{e6}rt",
        "body": {"contentType": "html", "content": "<p>Start and end</p>"}
    });
    let full = message_from_value(&value, HydrationProjection::Full, None).unwrap();
    assert_eq!(full.body_text, None);
    assert_eq!(
        full.body_html,
        Some(vec![bifrost_types::BodyPart::Html(
            "<p>Start and end</p>".into()
        )])
    );
    let preview = message_from_value(&value, HydrationProjection::Preview(3), None).unwrap();
    assert_eq!(
        preview.body_text.as_deref(),
        Some("St"),
        "the limit counts bytes"
    );
    assert_eq!(preview.body_html, None);
}

/// The user has to learn that somebody is missing before replying to all.
#[test]
fn a_recipient_without_an_address_marks_the_message_incomplete() {
    let kept = json!({"emailAddress": {"name": " ", "address": "kept@contoso.com"}});
    let lost = [
        json!({"emailAddress": {"name": "Unresolved"}}),
        json!({"emailAddress": {"name": "Unresolved", "address": " "}}),
        json!({"emailAddress": {"address": null}}),
        json!({}),
    ];
    for field in ["toRecipients", "ccRecipients", "bccRecipients", "replyTo"] {
        for entry in &lost {
            let value = json!({"id": "message", field: [entry, &kept]});
            let message = message_from_value(&value, HydrationProjection::Headers, None).unwrap();
            assert!(message.incomplete, "{field}: {entry}");
            let read = [message.to, message.cc, message.bcc, message.reply_to].concat();
            assert_eq!(read.len(), 1, "{field}: {entry}");
            assert_eq!(read[0].address, "kept@contoso.com");
            assert_eq!(read[0].name, None);
        }
    }
    for (from, incomplete) in [
        (lost[0].clone(), true),
        (json!({"emailAddress": {"name": "", "address": ""}}), false),
        (json!(null), false),
        (kept, false),
    ] {
        let value = json!({"id": "message", "from": from, "toRecipients": []});
        let message = message_from_value(&value, HydrationProjection::Headers, None).unwrap();
        assert_eq!(message.incomplete, incomplete, "{value}");
    }
}

#[test]
fn a_public_item_says_when_a_recipient_has_no_address() {
    let mailbox = |inside: &str| format!("<t:Mailbox>{inside}</t:Mailbox>");
    let kept = mailbox("<t:EmailAddress>kept@contoso.com</t:EmailAddress>");
    let named = mailbox("<t:Name>Unresolved</t:Name>");
    let read = |fields: &str| {
        let item = crate::ews::parse_get_item_response(&format!(
            r#"<m:Items><t:Message><t:ItemId Id="a"/>{fields}</t:Message></m:Items>"#
        ))
        .expect("GetItem parses");
        let folder = FolderId("public".into());
        message_from_ews_item(
            ObjectId("a".into()),
            &item,
            &folder,
            HydrationProjection::Headers,
        )
    };
    for field in ["ToRecipients", "CcRecipients", "BccRecipients", "ReplyTo"] {
        for lost in [named.as_str(), "<t:Mailbox/>"] {
            let message = read(&format!("<t:{field}>{lost}{kept}</t:{field}>"));
            assert!(message.incomplete, "{field}: {lost}");
            let read = [message.to, message.cc, message.bcc, message.reply_to].concat();
            assert_eq!(read.len(), 1, "{field}: {lost}");
        }
    }
    for (from, senders, incomplete) in [
        (named.as_str(), 0, true),
        ("<t:Mailbox/>", 0, false),
        (&kept, 1, false),
    ] {
        let message = read(&format!("<t:From>{from}</t:From>"));
        assert_eq!(
            (message.from.len(), message.incomplete),
            (senders, incomplete),
            "{from}"
        );
    }
}

#[test]
fn importance_read_maps_graph_wire_field() {
    assert_eq!(
        importance_from_graph(&json!({ "importance": "high" })),
        Importance::High
    );
    assert_eq!(
        importance_from_graph(&json!({ "importance": "low" })),
        Importance::Low
    );
    assert_eq!(
        importance_from_graph(&json!({ "importance": "normal" })),
        Importance::Normal
    );
    // Absent or unrecognized -> Normal.
    assert_eq!(importance_from_graph(&json!({})), Importance::Normal);
    assert_eq!(
        importance_from_graph(&json!({ "importance": "URGENT" })),
        Importance::Normal
    );
}

fn scripted_graph_account(
    bodies: Vec<serde_json::Value>,
) -> (
    GraphAccount,
    std::sync::Arc<bifrost_net::test_support::ScriptedDispatch>,
) {
    let bodies = bodies.into_iter().map(|body| Bytes::from(body.to_string()));
    scripted_account_of(bodies, "application/json")
}

fn scripted_account_of(
    bodies: impl Iterator<Item = Bytes>,
    content_type: &'static str,
) -> (
    GraphAccount,
    std::sync::Arc<bifrost_net::test_support::ScriptedDispatch>,
) {
    use bifrost_net::test_support::{Canned, ScriptedDispatch, scripted_account};
    use bifrost_net::{NetConfig, RetryPolicy, StaticTokenSource, TokenSource};
    use std::sync::Arc;

    let mut headers = http::header::HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::header::HeaderValue::from_static(content_type),
    );
    let script = ScriptedDispatch::new(bodies.map(|body| Canned::Response {
        status: http::StatusCode::OK,
        headers: headers.clone(),
        body,
    }));
    let token_source: Arc<dyn TokenSource> = Arc::new(StaticTokenSource::new("token", None));
    let net = scripted_account(
        &script,
        NetConfig::default(),
        Vec::new(),
        Arc::clone(&token_source),
        RetryPolicy::disabled(),
    );
    let client =
        GraphClient::with_account_net(net, "https://graph.contoso.test/v1.0", token_source);
    (
        GraphAccount::new_for_tests(client, PushMode::EwsStreaming),
        script,
    )
}

/// A draft saved with a quoted-local-part parent between two ordinary ids
/// reopens with all three, in order, and saves again: the References value
/// is read by the shared reader, not split on whitespace.
#[tokio::test]
async fn a_reopened_draft_keeps_a_quoted_reference_whole() {
    let entries: Vec<String> = ["<first@x>", "<\"case 42\"@acme.no>", "<last@x>"]
        .map(String::from)
        .to_vec();
    let (account, _script) = scripted_graph_account(vec![
        json!({ "id": "draft-1", "isDraft": true }),
        json!({ "id": "draft-1" }),
        json!({
            "id": "draft-1",
            "singleValueExtendedProperties": [
                {
                    "id": "String 0x1039",
                    "value": bifrost_types::message_id::references_value(&entries),
                },
            ],
        }),
    ]);
    let message = message_hydrate(
        account,
        ObjectId("draft-1".to_string()),
        HydrationProjection::Headers,
    )
    .await
    .expect("draft hydrates");
    assert_eq!(message.references, entries);
    bifrost_types::message_id::validate_references(
        &message.references,
        bifrost_types::Protocol::Graph,
        bifrost_types::AccountOperation::DraftUpdate,
    )
    .expect("the reopened entries save again");
}

/// A reopened draft reads its threading from the extended properties its
/// writes carried, not from headers Exchange renders only at send: a
/// present property wins over a stale header, and a confirmed-absent one
/// reads as cleared even though a header still names a value.
#[tokio::test]
async fn a_reopened_draft_reads_threading_from_its_extended_properties() {
    let (account, script) = scripted_graph_account(vec![
        json!({
            "id": "draft-1",
            "isDraft": true,
            "internetMessageHeaders": [
                { "name": "In-Reply-To", "value": "<stale@x>" },
                { "name": "References", "value": "<cleared@x>" },
            ],
        }),
        json!({
            "id": "draft-1",
            "singleValueExtendedProperties": [
                { "id": "String 0x1042", "value": "<parent@x>" },
            ],
        }),
        json!({ "id": "draft-1" }),
    ]);
    let message = message_hydrate(
        account,
        ObjectId("draft-1".to_string()),
        HydrationProjection::Headers,
    )
    .await
    .expect("draft hydrates");
    assert_eq!(message.in_reply_to.as_deref(), Some("<parent@x>"));
    assert!(message.references.is_empty(), "{:?}", message.references);

    let requests = script.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[0].url.as_str().contains("isDraft"),
        "{}",
        requests[0].url
    );
    for (request, tag) in requests[1..].iter().zip(["0x1042", "0x1039"]) {
        let url = request.url.as_str();
        assert!(
            url.contains("/messages/draft-1?$select=id&$expand="),
            "{url}"
        );
        assert!(url.contains("singleValueExtendedProperties"), "{url}");
        assert!(url.contains(tag), "{url}");
    }
}

/// A sent or received message keeps reading what was on the wire, with no
/// extra request.
#[tokio::test]
async fn a_non_draft_reads_threading_from_its_headers_only() {
    let (account, script) = scripted_graph_account(vec![json!({
        "id": "m-1",
        "isDraft": false,
        "internetMessageHeaders": [
            { "name": "In-Reply-To", "value": "<a@x>" },
            { "name": "References", "value": "<r@x> <a@x>" },
        ],
    })]);
    let message = message_hydrate(
        account,
        ObjectId("m-1".to_string()),
        HydrationProjection::Headers,
    )
    .await
    .expect("message hydrates");
    assert_eq!(message.in_reply_to.as_deref(), Some("<a@x>"));
    assert_eq!(message.references, vec!["<r@x>", "<a@x>"]);
    assert_eq!(script.requests().len(), 1);
}

#[test]
fn threading_property_decoder_confirms_state_or_refuses() {
    use crate::account::pim::hydrate::threading_property_from_value;

    assert_eq!(
        threading_property_from_value(&json!({ "id": "d" }), "d", 0x1042),
        Ok(None)
    );
    assert_eq!(
        threading_property_from_value(
            &json!({ "id": "d", "singleValueExtendedProperties": [
                { "id": "string 0x00001042", "value": "<p@x>" }
            ] }),
            "d",
            0x1042
        ),
        Ok(Some("<p@x>".to_string()))
    );
    for bad in [
        json!({}),
        json!(null),
        json!({ "id": "other" }),
        json!({ "id": "d", "singleValueExtendedProperties": {} }),
        json!({ "id": "d", "singleValueExtendedProperties": [{ "id": "String 0x1039", "value": "v" }] }),
        json!({ "id": "d", "singleValueExtendedProperties": [{ "id": "String 0x1042" }] }),
        json!({ "id": "d", "singleValueExtendedProperties": [
            { "id": "String 0x1042", "value": "a" },
            { "id": "String 0x1042", "value": "b" }
        ] }),
    ] {
        assert!(
            threading_property_from_value(&bad, "d", 0x1042).is_err(),
            "{bad}"
        );
    }
}
