use super::*;
use crate::account::containers::folder_from_container;
use crate::account::hydration::PREVIEW_FETCH_BYTES;
use crate::account::message_targets::{decoded_targets, resolved_targets};
use crate::account::test_support::scripted_account_parts;
use crate::connection::test_support::{driver_pair, preauth_greeting, read_line, respond, tag_of};
use crate::types::Flag;
use bifrost_types::container::MutationTarget;
use bifrost_types::{ContainerId, FolderId, MembershipScope};

/// What the server answers for a message when its start is asked for.
fn start_of(raw: &[u8]) -> crate::types::FetchResponse {
    let split = bifrost_mime::split_header_block(raw);
    let header = [split.header, split.separator].concat();
    let section = |name: &str, data: Vec<u8>| crate::types::fetch::BodySection {
        section: name.to_owned(),
        origin: Some(0),
        data: Some(data.into()),
    };
    crate::types::FetchResponse {
        uid: Some(2),
        body_sections: vec![
            section("HEADER", header),
            section("TEXT", split.body.to_vec()),
        ],
        ..Default::default()
    }
}

fn whole(raw: &[u8]) -> crate::types::FetchResponse {
    crate::types::FetchResponse {
        uid: Some(2),
        body_sections: vec![crate::types::fetch::BodySection {
            section: String::new(),
            origin: None,
            data: Some(raw.to_vec().into()),
        }],
        ..Default::default()
    }
}

fn hydrated(fetch: crate::types::FetchResponse, projection: HydrationProjection) -> Message {
    fetch_to_message(
        &MailboxName::new("INBOX").expect("valid mailbox"),
        crate::types::UidValidity::new(9).expect("valid protocol test value"),
        fetch,
        projection,
    )
    .expect("the answer has all that was asked for")
}

#[tokio::test]
async fn hydrate_preserves_shared_inventory_memberships() {
    let (conn, mut server) = driver_pair(&preauth_greeting("IMAP4rev1")).await;
    let mut parts = scripted_account_parts(conn, 1);
    parts.capabilities.pim_methods.message_hydrate = true;
    let account = ImapAccount::new(parts);
    let folder = MailboxName::new("#user/alice/INBOX").unwrap();
    let owner = bifrost_types::PrincipalId("alice".into());
    account
        .folders
        .ingest_shared(vec![crate::account::folder_registry::SharedFolderEntry {
            info: crate::types::MailboxInfo {
                name: folder.clone(),
                ..Default::default()
            },
            owner: owner.clone(),
            rights: None,
            namespace_prefix: "#user/".into(),
        }]);
    let epoch = crate::types::UidValidity::new(7).unwrap();
    let inventory = crate::account::inventory::fetch_to_inventory(
        &folder,
        epoch,
        crate::types::FetchResponse {
            uid: Some(1),
            flags: Some(Vec::new()),
            ..Default::default()
        },
        Some(&owner),
    )
    .unwrap();
    let script = tokio::spawn(async move {
        let select = read_line(&mut server).await;
        respond(&mut server, &format!(
            "* FLAGS (\\Seen)\r\n* 1 EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY 7] epoch\r\n{} OK selected\r\n",
            tag_of(&select),
        )).await;
        let fetch = read_line(&mut server).await;
        assert!(fetch.contains("UID FETCH"), "{fetch}");
        respond(
            &mut server,
            &format!(
                "* 1 FETCH (UID 1 FLAGS () BODY[HEADER]<0> {{2}}\r\n\r\n)\r\n{} OK fetched\r\n",
                tag_of(&fetch),
            ),
        )
        .await;
        server
    });
    let hydrated = message_hydrate(account, inventory.id.clone(), HydrationProjection::Headers)
        .await
        .unwrap();
    assert_eq!(hydrated.memberships, inventory.memberships);
    assert!(
        hydrated
            .memberships
            .contains(&MembershipScope::Owner(owner))
    );
    let _server = script.await.unwrap();
}

#[test]
fn locally_malformed_message_errors_carry_the_calling_operation() {
    // Id / cursor / mailbox-name decode.
    let err = folder_from_container(
        &super::super::DavScopeIndex::default(),
        &ContainerId("INBOX\r\nNOOP".to_owned()),
        AccountOperation::BulkMove,
    )
    .expect_err("a CRLF-bearing mailbox name is not valid");
    assert_eq!(err.operation(), Some(AccountOperation::BulkMove));

    let err = decoded_targets(
        &MutationTarget::Message(ObjectId("not-an-imap-id".to_owned())),
        AccountOperation::SetIsRead,
    )
    .expect_err("a foreign object id must not decode");
    assert_eq!(err.operation(), Some(AccountOperation::SetIsRead));

    let Err(err) = pim_operand([0u32], AccountOperation::UpdateFlags) else {
        panic!("uid 0 cannot ride an operand");
    };
    assert_eq!(err.operation(), Some(AccountOperation::UpdateFlags));

    let err = valid_uids(
        vec![DecodedObjectId::canonical(
            MailboxName::new("INBOX").expect("valid mailbox"),
            crate::types::UidValidity::new(2).expect("nonzero epoch"),
            crate::types::Uid::new(5).expect("valid protocol test value"),
        )],
        None,
        crate::account::envelope::WireView::Legacy,
        &crate::types::SelectedMailbox::default(),
        crate::types::UidValidity::new(3).expect("valid protocol test value"),
        AccountOperation::BulkDestroy,
    )
    .expect_err("a UIDVALIDITY change is refused");
    assert_eq!(err.operation(), Some(AccountOperation::BulkDestroy));

    let err = valid_uids(
        vec![DecodedObjectId::canonical(
            MailboxName::new("INBOX").expect("valid mailbox"),
            crate::types::UidValidity::new(3).expect("nonzero epoch"),
            crate::types::Uid::new(5).expect("valid protocol test value"),
        )],
        None,
        crate::account::envelope::WireView::Legacy,
        &crate::types::SelectedMailbox {
            uid_not_sticky: true,
            ..Default::default()
        },
        crate::types::UidValidity::new(3).expect("valid protocol test value"),
        AccountOperation::HydrateMessage,
    )
    .expect_err("an equal epoch on a UIDNOTSTICKY selection is refused");
    assert_eq!(err.operation(), Some(AccountOperation::HydrateMessage));

    // An equal epoch in another message view, or a historical id of unknown
    // view, is refused like a changed one; the same id in its own view reads.
    let legacy = DecodedObjectId::canonical(
        MailboxName::new("INBOX").expect("valid mailbox"),
        crate::types::UidValidity::new(3).expect("nonzero epoch"),
        crate::types::Uid::new(5).expect("valid protocol test value"),
    );
    let historical = crate::account::decode_object_id(
        &bifrost_types::ObjectId("imap2:5:INBOX:3:5".into()),
        AccountOperation::HydrateMessage,
    )
    .expect("a historical spelling decodes");
    let selected = crate::types::SelectedMailbox::default();
    let live = crate::types::UidValidity::new(3).expect("valid protocol test value");
    for (id, view) in [
        (legacy.clone(), crate::account::envelope::WireView::Accept),
        (
            historical.clone(),
            crate::account::envelope::WireView::Legacy,
        ),
    ] {
        valid_uids(
            vec![id],
            None,
            view,
            &selected,
            live,
            AccountOperation::HydrateMessage,
        )
        .expect_err("another view is refused");
    }
    assert_eq!(
        valid_uids(
            vec![legacy],
            None,
            crate::account::envelope::WireView::Legacy,
            &selected,
            live,
            AccountOperation::HydrateMessage,
        )
        .expect("its own view reads"),
        vec![5]
    );
}

#[test]
fn hydration_attrs_track_the_projection() {
    for projection in [
        HydrationProjection::Headers,
        HydrationProjection::Preview(64),
        HydrationProjection::Full,
        HydrationProjection::FullWithBlobs,
    ] {
        let attrs = attrs_for_hydration(projection);
        assert!(!attrs.contains(&FetchAttr::Envelope));
        assert!(attrs.contains(&FetchAttr::Uid));
    }

    let start = |section: &str, bytes| FetchAttr::BodySection {
        peek: true,
        section: Some(section.to_owned()),
        partial: Some((0, bytes)),
    };
    let sections = |projection| -> Vec<FetchAttr> {
        attrs_for_hydration(projection)
            .into_iter()
            .filter(|attr| matches!(attr, FetchAttr::BodySection { .. }))
            .collect()
    };
    let header = start("HEADER", 1024 * 1024 + 1);
    assert_eq!(
        sections(HydrationProjection::Headers),
        std::slice::from_ref(&header)
    );
    assert_eq!(
        sections(HydrationProjection::Preview(64)),
        [header.clone(), start("TEXT", PREVIEW_FETCH_BYTES)]
    );
    assert_eq!(
        sections(HydrationProjection::Preview(256 * 1024)),
        [header, start("TEXT", 256 * 1024)]
    );

    let full = attrs_for_hydration(HydrationProjection::Full);
    assert!(full.iter().any(|attr| matches!(
        attr,
        FetchAttr::BodySection {
            peek: true,
            section: None,
            partial: None,
        }
    )));
}

#[test]
fn hydrated_message_maps_importance_from_the_important_keyword() {
    let with = crate::types::FetchResponse {
        flags: Some(vec![Flag::from_imap_str("$Important")]),
        ..start_of(b"\r\n")
    };
    let folder = MailboxName::new("INBOX").expect("valid mailbox");
    let message = fetch_to_message(
        &folder,
        crate::types::UidValidity::new(9).expect("valid protocol test value"),
        with,
        HydrationProjection::Headers,
    )
    .expect("uid present");
    assert_eq!(message.importance, Importance::High);
    assert_eq!(
        message.memberships,
        vec![MembershipScope::Folder(FolderId("INBOX".to_owned()))]
    );
    assert!(
        message.body_text.is_none(),
        "a headers projection carries no body"
    );

    let without = start_of(b"\r\n");
    let message = fetch_to_message(
        &folder,
        crate::types::UidValidity::new(9).expect("valid protocol test value"),
        without,
        HydrationProjection::Headers,
    )
    .expect("uid present");
    assert_eq!(message.importance, Importance::Normal);
}

#[test]
fn full_hydration_decodes_multipart_into_text_html_and_attachments() {
    let fetch = crate::types::FetchResponse {
        uid: Some(2),
        body_sections: vec![crate::types::fetch::BodySection {
            section: String::new(),
            origin: None,
            data: Some(b"Subject: hi\r\nDate: Fri, 21 Nov 1997 09:55:06 -0600\r\nReferences: <a@test> <b@test>\r\nContent-Type: multipart/mixed; boundary=mix\r\n\r\n--mix\r\nContent-Type: multipart/alternative; boundary=alt\r\n\r\n--alt\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\ncaf=C3=A9\r\n--alt\r\nContent-Type: text/html\r\nContent-Transfer-Encoding: base64\r\n\r\nPGI+aHRtbDwvYj4=\r\n--alt--\r\n--mix\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename*=utf-8''report%20%C3%A6.pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERi0=\r\n--mix--\r\n".to_vec().into()),
        }],
        ..Default::default()
    };
    let folder = MailboxName::new("INBOX").expect("valid mailbox");
    let message = fetch_to_message(
        &folder,
        crate::types::UidValidity::new(9).expect("valid protocol test value"),
        fetch,
        HydrationProjection::FullWithBlobs,
    )
    .expect("uid present");
    assert_eq!(message.body_text.as_deref(), Some("café"));
    assert_eq!(
        message.body_html,
        Some(vec![bifrost_types::BodyPart::Html("<b>html</b>".into())])
    );
    assert_eq!(message.references, ["a@test", "b@test"]);
    assert!(message.date.is_some());
    assert_eq!(message.attachments.len(), 1);
    let attachment = &message.attachments[0];
    assert_eq!(attachment.filename.as_deref(), Some("report æ.pdf"));
    assert_eq!(attachment.content_type.as_deref(), Some("application/pdf"));
    assert!(
        matches!(&attachment.source, AttachmentSource::Inline(bytes) if bytes.as_ref() == b"%PDF-")
    );
}

#[test]
fn preview_projection_extracts_text_from_a_multipart_prefix() {
    let fetch = start_of(b"Content-Type: multipart/alternative; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\npreview prose\r\n--x--\r\n");
    let folder = MailboxName::new("INBOX").expect("valid mailbox");
    let message = fetch_to_message(
        &folder,
        crate::types::UidValidity::new(9).expect("valid protocol test value"),
        fetch,
        HydrationProjection::Preview(200),
    )
    .expect("uid present");
    assert_eq!(message.body_text.as_deref(), Some("preview prose"));
    assert!(
        message
            .body_text
            .as_deref()
            .is_none_or(|body| !body.contains("--x"))
    );
    assert!(message.attachments.is_empty());
}

#[test]
fn truncated_fetch_marks_the_message_incomplete() {
    let fetch = crate::types::FetchResponse { uid: Some(2), body_sections: vec![crate::types::fetch::BodySection { section: String::new(), origin: None, data: Some(b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: application/octet-stream\r\n\r\nprefix".to_vec().into()) }], ..Default::default() };
    let folder = MailboxName::new("INBOX").expect("valid mailbox");
    let message = fetch_to_message(
        &folder,
        crate::types::UidValidity::new(9).expect("valid protocol test value"),
        fetch,
        HydrationProjection::FullWithBlobs,
    )
    .expect("uid present");
    assert!(message.incomplete);
    assert_eq!(message.attachments.len(), 1);
    assert!(message.attachments[0].damaged);
}

/// An excerpt is what the caller asked for, whatever shape of message it was
/// taken from.
#[test]
fn a_preview_is_not_reported_as_an_incomplete_message() {
    let cut = "Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\n\r\nlong text";
    for (raw, projection, incomplete) in [
        (cut, HydrationProjection::Preview(4), false),
        ("\r\nlong text", HydrationProjection::Preview(4), false),
        (cut, HydrationProjection::Full, true),
    ] {
        let preview = matches!(projection, HydrationProjection::Preview(_));
        let fetch = if preview {
            start_of(raw.as_bytes())
        } else {
            whole(raw.as_bytes())
        };
        let message = fetch_to_message(
            &MailboxName::new("INBOX").expect("valid mailbox"),
            crate::types::UidValidity::new(9).expect("valid protocol test value"),
            fetch,
            projection,
        )
        .expect("uid present");
        let text = if preview { "long" } else { "long text" };
        assert_eq!(message.body_text.as_deref(), Some(text));
        assert_eq!(message.incomplete, incomplete, "{raw}");
    }
}

#[test]
fn a_preview_is_text_for_every_kind_of_mail() {
    let html = b"Content-Type: text/html\r\n\r\n<style>p {}</style><p>Hello <b>you</b>, and more";
    let message = hydrated(start_of(html), HydrationProjection::Preview(9));
    assert_eq!(message.body_text.as_deref(), Some("Hello you"));
    assert_eq!(message.body_html, None);
    assert!(!message.incomplete);

    // A mail to a big distribution list: the header takes more than the text
    // of a preview may, and neither cuts the other.
    let people: Vec<String> = (0..3000)
        .map(|index| format!("person{index}@example.org"))
        .collect();
    let raw = format!("To: {}\r\n\r\nHello", people.join(",\r\n "));
    assert!(raw.len() as u64 > PREVIEW_FETCH_BYTES);
    let message = hydrated(start_of(raw.as_bytes()), HydrationProjection::Preview(64));
    assert_eq!(message.to.len(), people.len());
    assert_eq!(message.body_text.as_deref(), Some("Hello"));
    assert!(!message.incomplete);
}

/// Every projection reads the same header, and says when somebody is missing.
#[test]
fn a_recipient_that_cannot_be_read_marks_the_message() {
    let header = "From: shop@example.org\r\nSubject: =?utf-8?q?S=C3=A6le?= \r\n\
                  In-Reply-To: parent@example.org\r\nReferences: <root@example.org>\r\n\
                  Date: Fri, 21 Nov 1997 09:55:06 -0600\r\n";
    for (fields, to, lost) in [
        ("To: ann@example.org, bob\r\n", 1, true),
        ("To: undisclosed-recipients:;\r\n", 0, false),
        ("To: team: ann@example.org, bob@example.org;\r\n", 2, false),
        ("To: ann@example.org\r\nReply-To: payroll\r\n", 1, true),
        ("Bcc: bob\r\n", 0, true),
    ] {
        let raw = format!("{header}{fields}\r\ntext");
        for projection in [
            HydrationProjection::Headers,
            HydrationProjection::Preview(9),
            HydrationProjection::Full,
        ] {
            let fetch = if projection == HydrationProjection::Full {
                whole(raw.as_bytes())
            } else {
                start_of(raw.as_bytes())
            };
            let message = hydrated(fetch, projection);
            assert_eq!(message.to.len(), to, "{fields}");
            assert_eq!(message.incomplete, lost, "{fields}");
            assert!(message.reply_to.is_empty());
            assert_eq!(message.subject.as_deref(), Some("S\u{e6}le"));
            assert_eq!(message.in_reply_to.as_deref(), Some("parent@example.org"));
            assert_eq!(message.references, ["root@example.org"]);
            assert!(message.date.is_some());
        }
    }
}

/// The header is asked for up to a limit, and the cut can fall anywhere around
/// its end. The text shows behind all of them.
#[test]
fn only_a_header_over_the_limit_marks_the_message() {
    let limit = MimeLimits::default().max_header_bytes;
    let last = "\r\nTo: ann@example.org\r\n";
    for size in [
        limit - 2,
        limit - 1,
        limit,
        limit + 1,
        limit + 2,
        limit + 99,
    ] {
        let long = "x".repeat(size - last.len() - "X-Long: ".len());
        let header = format!("X-Long: {long}{last}\r\n");
        for text in ["", "Hello"] {
            let mut fetch = start_of(format!("{header}{text}").as_bytes());
            let sent = header.len().min(limit + 1);
            fetch.body_sections[0].data = Some(header.as_bytes()[..sent].to_vec().into());
            for projection in [
                HydrationProjection::Headers,
                HydrationProjection::Preview(9),
            ] {
                let message = hydrated(fetch.clone(), projection);
                assert_eq!(message.incomplete, size > limit, "{size}");
                if size <= limit {
                    assert_eq!(message.to.len(), 1, "{size}");
                }
                if projection != HydrationProjection::Headers {
                    assert_eq!(message.body_text.as_deref(), Some(text), "{size}");
                }
            }
        }
    }
}

/// A forwarded message is one file: damage inside it is no damage to the mail,
/// and its parts do not use up the limit of the parts beside it.
#[test]
fn a_forward_is_one_whole_file() {
    let attached = "--open\r\n\r\npart\r\n".repeat(MimeLimits::default().max_parts);
    let raw = format!(
        "Content-Type: multipart/mixed; boundary=x\r\n\r\n\
         --x\r\nContent-Type: message/rfc822\r\n\r\n\
         Content-Type: multipart/mixed; boundary=open\r\n\r\n{attached}\
         --x\r\nContent-Type: application/pdf; name=a.pdf\r\n\r\npdf\r\n--x--\r\n"
    );
    let fetch = crate::types::FetchResponse {
        uid: Some(2),
        body_sections: vec![crate::types::fetch::BodySection {
            section: String::new(),
            origin: None,
            data: Some(raw.into_bytes().into()),
        }],
        ..Default::default()
    };
    let message = fetch_to_message(
        &MailboxName::new("INBOX").expect("valid mailbox"),
        crate::types::UidValidity::new(9).expect("valid protocol test value"),
        fetch,
        HydrationProjection::FullWithBlobs,
    )
    .expect("uid present");
    assert!(!message.incomplete);
    assert_eq!(message.attachments.len(), 2);
    assert!(message.attachments.iter().all(|file| !file.damaged));
}

#[tokio::test]
async fn fetched_server_thread_handles_resolve_current_members() {
    for (objectid, gmail, expected) in [
        (
            Some("T-objectid"),
            Some(1234),
            "UID SEARCH THREADID T-objectid",
        ),
        (None, Some(1234), "UID SEARCH X-GM-THRID 1234"),
    ] {
        let (conn, mut server) =
            driver_pair(&preauth_greeting("IMAP4rev1 OBJECTID X-GM-EXT-1")).await;
        let account = ImapAccount::new(scripted_account_parts(conn, 1));
        let folder = MailboxName::new("INBOX").unwrap();
        account
            .folders
            .replace_personal(vec![crate::types::MailboxInfo {
                name: folder.clone(),
                ..Default::default()
            }]);
        let fetch = crate::types::FetchResponse {
            uid: Some(1),
            flags: Some(Vec::new()),
            thread_id: objectid.map(|id| crate::types::validated::ObjectId::new(id).unwrap()),
            gmail_thread_id: gmail.map(crate::types::GmailThreadId::new),
            ..Default::default()
        };
        let inventory = super::super::inventory::fetch_to_inventory(
            &folder,
            crate::types::UidValidity::new(7).expect("valid protocol test value"),
            fetch.clone(),
            None,
        )
        .unwrap();
        // The same conversation seen in another folder and epoch carries
        // the same account-scoped id, so a consumer can group on it.
        let elsewhere = super::super::inventory::fetch_to_inventory(
            &MailboxName::new("Sent").unwrap(),
            crate::types::UidValidity::new(42).expect("valid protocol test value"),
            fetch.clone(),
            None,
        )
        .unwrap();
        let message = fetch_to_message(
            &folder,
            crate::types::UidValidity::new(7).expect("valid protocol test value"),
            crate::types::FetchResponse {
                body_sections: start_of(b"\r\n").body_sections,
                ..fetch
            },
            HydrationProjection::Headers,
        )
        .unwrap();
        assert_eq!(inventory.thread_id, message.thread_id);
        assert_eq!(inventory.memberships, message.memberships);
        assert_eq!(elsewhere.thread_id, message.thread_id);
        let thread = message.thread_id.unwrap();
        let script = tokio::spawn(async move {
            let select = read_line(&mut server).await;
            respond(&mut server, &format!(
                "* 2 EXISTS\r\n* 0 RECENT\r\n* FLAGS (\\Seen)\r\n* OK [UIDVALIDITY 7] epoch\r\n{} OK selected\r\n",
                tag_of(&select),
            )).await;
            let search = read_line(&mut server).await;
            assert!(search.contains(expected), "unexpected command: {search}");
            respond(
                &mut server,
                &format!("* SEARCH 1 9\r\n{} OK searched\r\n", tag_of(&search),),
            )
            .await;
            server
        });
        let ids = resolved_targets(
            &account,
            &MutationTarget::Thread(thread),
            ThreadScope::Account,
            AccountOperation::SetIsRead,
        )
        .await
        .unwrap();
        assert_eq!(
            ids.iter().map(|id| id.uid.get()).collect::<Vec<_>>(),
            [1, 9]
        );
        assert!(ids.iter().all(|id| id.folder == folder
            && id.uidvalidity
                == crate::types::UidValidity::new(7).expect("valid protocol test value")));
        let _server = script.await.unwrap();
    }
}
