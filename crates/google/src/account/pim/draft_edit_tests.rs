use super::super::compose::{draft_edit, draft_write};
use super::super::test_support::{ok_json, scripted_client};
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bifrost_net::test_support::Canned;
use bifrost_types::{AttachmentHandle, AttachmentInline, DraftHandle, IdentityId};
use bytes::Bytes;
use std::sync::Arc;

const DEFAULT: &str = "default@example.test";

fn answer(value: serde_json::Value) -> Canned {
    ok_json(value.to_string().leak().as_bytes())
}

async fn draft_update(
    client: Arc<crate::client::GmailClient>,
    patch: DraftPatch,
) -> Result<(), AccountError> {
    let draft = DraftHandle("d".into());
    match draft_edit(Arc::clone(&client), DEFAULT.into(), draft, patch).await? {
        Some(edited) => draft_write(client, edited).await,
        None => Ok(()),
    }
}

/// Saves the patch over a stored draft. Returns the result with the query of
/// the read and the octets of the write, if they were sent.
async fn save(
    stored: &[u8],
    patch: DraftPatch,
) -> (Result<(), AccountError>, Option<String>, Option<Vec<u8>>) {
    let draft = serde_json::json!({"id": "d", "message": {
        "id": "m", "threadId": "t", "raw": URL_SAFE_NO_PAD.encode(stored)
    }});
    let (client, script) = scripted_client(vec![answer(draft.clone()), answer(draft)]);
    let result = draft_update(client, patch).await;
    let requests = script.requests();
    let read = requests
        .first()
        .and_then(|request| request.url.query().map(str::to_owned));
    let written = requests.get(1).map(|request| {
        assert_eq!(request.method, http::Method::PUT);
        let body: serde_json::Value =
            serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["message"]["threadId"], "t");
        URL_SAFE_NO_PAD
            .decode(body["message"]["raw"].as_str().unwrap())
            .unwrap()
    });
    (result, read, written)
}

fn patch(fill: impl FnOnce(&mut DraftPatch)) -> DraftPatch {
    let mut patch = DraftPatch::default();
    fill(&mut patch);
    patch
}

fn file(name: &str, data: &'static [u8]) -> AttachmentInline {
    AttachmentInline {
        filename: name.into(),
        mime: "application/pdf".into(),
        data: Bytes::from_static(data),
        inline: false,
        content_id: None,
    }
}

fn read(raw: &[u8]) -> bifrost_mime::DecodedSections {
    bifrost_mime::select_sections(&bifrost_mime::parse_message(raw))
}

fn is_data_refusal(error: &AccountError) -> bool {
    error.unsupported_reason() == Some(UnsupportedReason::DataRepresentation)
        && error.operation() == Some(OP)
}

/// The user changed the subject. Text in an unknown state, a picture inside its
/// HTML, a list that does not parse and a label nobody here knows are not the
/// edit's business.
#[tokio::test]
async fn a_subject_edit_changes_nothing_else() {
    let body = b"preamble\r\n--r\r\nContent-Type: text/html; charset=utf-8\r\n\r\nA\xffB\r\n\
        --r\r\nContent-Type: image/png\r\nContent-ID: <logo@x>\r\n\
        Content-Transfer-Encoding: base64\r\n\r\n!!!\r\n--r--\r\nepilogue";
    let header = "Received: from somewhere\r\n by gmailapi\r\nDate: Thu, 1 Jan 2026 00:00:00 +0000\r\n\
        Message-ID: <old@x>\r\nDKIM-Signature: v=1;\r\n b=abc\r\n\
        From: Me <me@example.test>\r\nSender: agent@example.test\r\n\
        To: kept@example.test, rejected-item\r\nSensitivity: Company-Confidential\r\n\
        Subject: old\r\nDisposition-Notification-To: me@example.test\r\n\
        Content-Type: multipart/related;\r\n boundary=r\r\nMIME-Version: 1.0\r\n\r\n";
    let stored = [header.as_bytes(), body].concat();
    let (result, read, written) = save(
        &stored,
        patch(|patch| patch.subject = Some(Some("new".into()))),
    )
    .await;
    result.unwrap();
    assert_eq!(read.as_deref(), Some("format=raw"));
    let expected = "From: Me <me@example.test>\r\nSender: agent@example.test\r\n\
        To: kept@example.test, rejected-item\r\nSensitivity: Company-Confidential\r\n\
        Disposition-Notification-To: me@example.test\r\n\
        Content-Type: multipart/related;\r\n boundary=r\r\nMIME-Version: 1.0\r\n\
        Subject: new\r\n\r\n";
    assert_eq!(
        String::from_utf8_lossy(&written.unwrap()),
        String::from_utf8_lossy(&[expected.as_bytes(), body].concat())
    );
}

#[tokio::test]
async fn an_edit_of_nothing_proves_the_draft_and_writes_nothing() {
    for nothing in [
        DraftPatch::default(),
        patch(|patch| patch.attachments_uploaded = Some(Vec::new())),
    ] {
        let (result, read, written) = save(b"Subject: a\r\n\r\nb", nothing).await;
        result.unwrap();
        assert_eq!(read.as_deref(), Some("format=minimal"));
        assert!(written.is_none());
    }
}

#[tokio::test]
async fn an_upload_handle_is_refused_before_any_request() {
    let handle =
        patch(|patch| patch.attachments_uploaded = Some(vec![AttachmentHandle("h".into())]));
    let (result, read, _) = save(b"Subject: a\r\n\r\nb", handle).await;
    assert!(matches!(
        result.unwrap_err().kind(),
        bifrost_types::AccountErrorKind::Unsupported(AccountOperation::AttachmentUpload)
    ));
    assert!(read.is_none());
}

#[tokio::test]
async fn a_draft_without_its_octets_is_not_replaced() {
    for raw in [serde_json::Value::Null, "!!!".into()] {
        let draft = serde_json::json!({"id": "d", "message": {
            "id": "m", "threadId": "t", "raw": raw
        }});
        let (client, script) = scripted_client(vec![answer(draft.clone()), answer(draft)]);
        let subject = patch(|patch| patch.subject = Some(None));
        let result = draft_update(client, subject).await;
        assert!(matches!(
            result.unwrap_err().kind(),
            bifrost_types::AccountErrorKind::Protocol(_)
        ));
        assert_eq!(script.requests().len(), 1);
    }
}

#[tokio::test]
async fn the_saved_sender_follows_the_patch() {
    let explicit = Some(Some(Address::bare("explicit@example.test")));
    for (identity, from, expected) in [
        (Some("alias@example.test"), None, "alias@example.test"),
        (
            Some("alias@example.test"),
            explicit,
            "explicit@example.test",
        ),
        (Some("alias@example.test"), Some(None), DEFAULT),
        (None, None, "stored@example.test"),
    ] {
        let edit = patch(|patch| {
            patch.identity = identity.map(|address| IdentityId(address.to_owned()));
            patch.from = from;
            patch.subject = Some(Some("s".into()));
        });
        let (result, _, written) = save(b"From: stored@example.test\r\n\r\nb", edit).await;
        result.unwrap();
        let headers = bifrost_mime::parse_message(&written.unwrap()).headers;
        let addresses = headers.addresses("From");
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses[0].address, expected);
    }
}

#[test]
fn a_new_author_takes_the_receipt_and_drops_the_old_agent() {
    let edit = |stored: &str, from: Option<Address>| {
        let edit = patch(|patch| {
            patch.subject = Some(Some("s".into()));
            patch.from = from.map(Some);
        });
        let raw = edit_draft(stored.as_bytes(), edit, DEFAULT).unwrap();
        let headers = bifrost_mime::parse_message(&raw).headers;
        ["From", "Sender", "Disposition-Notification-To"]
            .map(|name| headers.get_all(name).collect::<Vec<_>>().join("|"))
    };
    let stored = "From: Old <old@x.test>\r\nSender: agent@x.test\r\n\
        Disposition-Notification-To: old@X.test\r\n\r\nb";
    let new = || Some(Address::bare("new@x.test"));
    assert_eq!(edit(stored, new()), ["new@x.test", "", "new@x.test"]);
    // Another name for the same author changes neither.
    assert_eq!(
        edit(stored, Some(Address::named("Name", "old@x.test"))),
        ["Name <old@x.test>", "agent@x.test", "old@X.test"]
    );
    // A receipt the user sent elsewhere, or one of two authors, stays.
    for stored in [
        "From: old@x.test\r\nDisposition-Notification-To: desk@x.test\r\n\r\nb",
        "From: old@x.test, desk@x.test\r\nDisposition-Notification-To: desk@x.test\r\n\r\nb",
    ] {
        assert_eq!(edit(stored, new()), ["new@x.test", "", "desk@x.test"]);
    }
    // A draft always names a sender.
    assert_eq!(edit("Subject: a\r\n\r\nb", None), [DEFAULT, "", ""]);
    // The agent acted for somebody else than the account.
    assert_eq!(
        edit("From:\r\nSender: agent@x.test\r\n\r\nb", None),
        [DEFAULT, "", ""]
    );
}

/// The user sends back the files as hydration listed them, and the name that a
/// reader sees is enough to find a stored one again.
#[tokio::test]
async fn a_file_under_an_unsafe_name_is_kept() {
    let stored = b"From: a@x.test\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
        --b\r\n\r\nhi\r\n\
        --b\r\nContent-Type: application/pdf\r\n\
        Content-Disposition: attachment; filename=\"../a.pdf\"\r\n\r\npdf\r\n--b--\r\n";
    for name in ["..a.pdf", "../a.pdf"] {
        let files = vec![file(name, b"pdf")];
        let edit = patch(|patch| patch.attachments_inline = Some(files));
        let (result, _, written) = save(stored, edit).await;
        result.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&written.unwrap()),
            String::from_utf8_lossy(stored)
        );
    }
}

const SECTIONS: &[u8] = b"From: a@x.test\r\nSensitivity: Private\r\nMIME-Version: 1.0\r\n\
    Content-Type: multipart/mixed; boundary=m\r\n\r\n\
    --m\r\n\r\nnotice\r\n\
    --m\r\nContent-Type: multipart/alternative; boundary=n\r\n\r\n\
    --n\r\n\r\nplain\r\n--n\r\nContent-Type: text/html\r\n\r\nhtml\r\n--n--\r\n\
    --m\r\nContent-Type: application/pdf; name=a.pdf\r\n\r\npdf\r\n--m--\r\n";

/// A body edit writes the body again, and the other form, the files and the
/// label stay.
#[tokio::test]
async fn a_body_edit_keeps_the_other_form_the_files_and_the_fields() {
    let (result, _, written) = save(
        SECTIONS,
        patch(|patch| patch.body_text = Some(Some("new".into()))),
    )
    .await;
    result.unwrap();
    let saved = bifrost_mime::parse_message(&written.unwrap());
    assert_eq!(saved.headers.get("Sensitivity"), Some("Private"));
    assert_eq!(saved.headers.get_all("MIME-Version").count(), 1);
    assert_eq!(saved.headers.get_all("Content-Type").count(), 1);
    let content = bifrost_mime::select_sections(&saved);
    assert_eq!(content.sections.len(), 1);
    assert_eq!(content.sections[0].text.as_deref(), Some("new\r\n"));
    assert_eq!(content.sections[0].html.as_ref().unwrap().len(), 2);
    assert_eq!(content.attachments.len(), 1);
    assert_eq!(content.attachments[0].filename.as_deref(), Some("a.pdf"));
}

/// Bytes that are invalid in the declared charset read as a replacement
/// character. Writing that back would destroy what the draft holds, unless the
/// edit replaces that text anyway.
#[tokio::test]
async fn damaged_content_stops_an_edit_only_if_it_would_be_written_again() {
    let text = b"From: a@x.test\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nA\xffB";
    let html = Some(Some("<p>new</p>".to_owned()));
    let (result, _, written) = save(text, patch(|patch| patch.body_html = html.clone())).await;
    assert!(is_data_refusal(&result.unwrap_err()));
    assert!(written.is_none());
    let whole = patch(|patch| {
        patch.body_html = html.clone();
        patch.body_text = Some(None);
    });
    let (result, _, written) = save(text, whole).await;
    result.unwrap();
    assert!(written.is_some());

    // The transfer encoding is no different.
    let encoded = b"From: a@x.test\r\nContent-Transfer-Encoding: base64\r\n\r\nQUJD!REVG";
    let (result, ..) = save(encoded, patch(|patch| patch.body_html = html.clone())).await;
    assert!(is_data_refusal(&result.unwrap_err()));
    let whole = patch(|patch| {
        patch.body_html = html.clone();
        patch.body_text = Some(None);
    });
    save(encoded, whole).await.0.unwrap();
}

/// The charset of a file, its description and its octets are not the edit's
/// business, and a damaged file is not made to look whole.
#[tokio::test]
async fn a_body_edit_copies_the_files_as_stored() {
    let csv = "Content-Type: text/csv; charset=iso-8859-1; name=a.csv\r\n\
        Content-Description: d\r\nContent-Transfer-Encoding: base64\r\n\r\nQUJD!REVG\r\n";
    let stored = format!(
        "From: a@x.test\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
         --b\r\n\r\nhi\r\n--b\r\n{csv}--b--\r\n"
    );
    let kept = AttachmentInline {
        mime: "text/csv".into(),
        ..file("a.csv", b"ABCDEF")
    };
    for files in [None, Some(vec![kept, file("b.pdf", b"new")])] {
        let count = files.as_ref().map_or(1, Vec::len);
        let edit = patch(|patch| {
            patch.body_html = Some(Some("<p>new</p>".into()));
            patch.attachments_inline = files;
        });
        let (result, _, written) = save(stored.as_bytes(), edit).await;
        result.unwrap();
        let written = written.unwrap();
        let (fields, payload) = csv.split_once("\r\n\r\n").unwrap();
        let text = String::from_utf8_lossy(&written);
        assert!(
            text.contains(&format!(
                "{fields}\r\nContent-Disposition: attachment\r\n\r\n{payload}"
            )),
            "{text}"
        );
        assert_eq!(read(&written).attachments.len(), count);
    }
}

/// The user can take a broken file out of a draft, and the text that came with
/// it is not written again.
#[tokio::test]
async fn a_file_edit_leaves_the_text_alone() {
    let stored = b"From: a@x.test\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
        --b\r\nContent-Type: text/plain; charset=utf-8; format=flowed\r\n\r\nA\xffB\r\n\
        --b\r\nContent-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\n\r\n!!!\r\n--b--\r\n";
    let (result, _, written) = save(
        stored,
        patch(|patch| patch.attachments_inline = Some(Vec::new())),
    )
    .await;
    result.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&written.unwrap()),
        String::from_utf8_lossy(
            b"From: a@x.test\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
            --b\r\nContent-Type: text/plain; charset=utf-8; format=flowed\r\n\r\nA\xffB\r\n--b--\r\n"
        )
    );
}

/// A save in between must not change what a later edit does.
#[test]
fn a_save_leaves_the_sections_as_they_were_for_the_next_edit() {
    let stored = b"Content-Type: multipart/alternative; boundary=a\r\n\r\n\
        --a\r\nContent-Type: text/calendar\r\n\r\ninvite\r\n\
        --a\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
        --b\r\nContent-Type: text/plain\r\n\r\nIntroduction\r\n\
        --b\r\nContent-Type: text/html\r\n\r\nExplanation\r\n--b--\r\n--a--\r\n";
    let before = read(stored).sections;
    let after = read(&bifrost_mime::replace_body(stored, &before, None).unwrap()).sections;
    assert_eq!(BodySection::rich(&before).unwrap().len(), 2);
    assert_eq!(BodySection::rich(&after).unwrap().len(), 2);
    for body in [before, after] {
        assert_eq!(patched_body(body, None, Some(None)), []);
    }
}

#[test]
fn a_body_patch_replaces_or_clears_one_whole_form() {
    use bifrost_types::BodyPart;
    let section = |text: Option<&str>, html: Option<&str>| BodySection {
        text: text.map(Into::into),
        html: html.map(|html| vec![BodyPart::Html(html.into())]),
    };
    let stored = vec![section(Some("notice"), None), section(Some("p"), Some("h"))];
    let set = |value: &str| Some(Some(value.to_owned()));
    let clear = Some(None);
    for (text, html, expected) in [
        (None, None, stored.clone()),
        (None, set("H"), vec![section(Some("notice\np"), Some("H"))]),
        (
            set("T"),
            None,
            vec![BodySection {
                text: Some("T".into()),
                html: Some(vec![
                    BodyPart::Plain("notice".into()),
                    BodyPart::Html("h".into()),
                ]),
            }],
        ),
        (set("T"), set("H"), vec![section(Some("T"), Some("H"))]),
        (
            clear.clone(),
            None,
            vec![section(Some("notice"), None), section(None, Some("h"))],
        ),
        (
            None,
            clear.clone(),
            vec![section(Some("notice"), None), section(Some("p"), None)],
        ),
        (clear.clone(), set("H"), vec![section(None, Some("H"))]),
        (set("T"), clear.clone(), vec![section(Some("T"), None)]),
        (clear.clone(), clear.clone(), vec![]),
    ] {
        assert_eq!(
            patched_body(stored.clone(), text.clone(), html.clone()),
            expected,
            "{text:?} {html:?}"
        );
    }
    let plain_only = vec![section(Some("a"), None)];
    assert_eq!(patched_body(plain_only, clear, None), []);
    // An incomplete plain text never becomes the text of the new HTML.
    let mixed = vec![section(Some("a"), None), section(None, Some("b"))];
    assert_eq!(
        patched_body(mixed, None, set("H")),
        [section(None, Some("H"))]
    );
}
