use super::*;

#[test]
fn select_alternative_prefers_last_representation() {
    let message = crate::parse_message(b"Content-Type: multipart/alternative; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nplain\r\n--x\r\nContent-Type: text/html\r\n\r\n<b>html</b>\r\n--x--\r\n");
    let selected = select_body(&message);
    assert_eq!(selected.text.as_deref(), Some("plain"));
    assert_eq!(selected.html.as_deref(), Some("<b>html</b>"));
}

/// The common "HTML with inline images" shape: the richest alternative is a
/// nested `multipart/related`, not a bare `text/html`. Skipping non-text
/// alternatives loses the HTML body AND its `cid:` assets entirely.
#[test]
fn select_alternative_recurses_into_a_nested_related_alternative() {
    let message = crate::parse_message(b"Content-Type: multipart/alternative; boundary=alt\r\n\r\n--alt\r\nContent-Type: text/plain\r\n\r\nplain\r\n--alt\r\nContent-Type: multipart/related; boundary=rel\r\n\r\n--rel\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:asset\">\r\n--rel\r\nContent-Type: image/png\r\nContent-ID: <asset>\r\n\r\ndata\r\n--rel--\r\n--alt--\r\n");
    let selected = select_body(&message);
    assert_eq!(selected.text.as_deref(), Some("plain"));
    assert_eq!(selected.html.as_deref(), Some("<img src=\"cid:asset\">"));
    assert_eq!(selected.attachments.len(), 1);
    assert!(selected.attachments[0].inline);
}

/// Rule 9 fills in for an ABSENT disposition. An explicit `attachment` is the
/// sender's answer and a `cid:` reference does not overrule it.
#[test]
fn select_cid_reference_does_not_override_an_explicit_disposition() {
    let message = crate::parse_message(b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/html\r\n\r\n<img src=cid:image>\r\n--x\r\nContent-Type: image/png\r\nContent-Disposition: attachment\r\nContent-ID: <image>\r\n\r\ndata\r\n--x--\r\n");
    assert!(!select_body(&message).attachments[0].inline);
}

/// The scheme is case-insensitive, the id is not (RFC 2392).
#[test]
fn select_cid_match_is_exact_on_the_id() {
    let message = crate::parse_message(b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/html\r\n\r\n<img src=CID:Image>\r\n--x\r\nContent-Type: image/png\r\nContent-ID: <Image>\r\n\r\ndata\r\n--x\r\nContent-Type: image/png\r\nContent-ID: <image>\r\n\r\ndata\r\n--x--\r\n");
    let selected = select_body(&message);
    assert!(selected.attachments[0].inline);
    assert!(!selected.attachments[1].inline);
}

#[test]
fn select_text_part_with_filename_is_an_attachment() {
    let message = crate::parse_message(b"Content-Type: text/plain; name=file.txt\r\n\r\nbody");
    let selected = select_body(&message);
    assert!(selected.text.is_none());
    assert_eq!(selected.attachments.len(), 1);
}

#[test]
fn select_related_start_part_is_body_rest_are_attachments() {
    let message = crate::parse_message(b"Content-Type: multipart/related; boundary=x; start=<root>\r\n\r\n--x\r\nContent-Type: image/png\r\nContent-ID: <asset>\r\n\r\ndata\r\n--x\r\nContent-Type: text/html\r\nContent-ID: <root>\r\n\r\n<img src=\"cid:asset\">\r\n--x--\r\n");
    let selected = select_body(&message);
    assert_eq!(selected.html.as_deref(), Some("<img src=\"cid:asset\">"));
    assert_eq!(selected.attachments.len(), 1);
    assert!(selected.attachments[0].inline);
}

#[test]
fn select_signed_takes_first_child_signature_is_attachment() {
    let message = crate::parse_message(b"Content-Type: multipart/signed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nbody\r\n--x\r\nContent-Type: application/pgp-signature\r\n\r\nsig\r\n--x--\r\n");
    let selected = select_body(&message);
    assert_eq!(selected.text.as_deref(), Some("body"));
    assert_eq!(selected.attachments.len(), 1);
}

#[test]
fn select_encrypted_yields_no_body_and_two_attachments() {
    let message = crate::parse_message(b"Content-Type: multipart/encrypted; boundary=x\r\n\r\n--x\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n--x\r\nContent-Type: application/octet-stream\r\n\r\ncipher\r\n--x--\r\n");
    let selected = select_body(&message);
    assert!(selected.text.is_none() && selected.html.is_none());
    assert_eq!(selected.attachments.len(), 2);
}

#[test]
fn select_inline_flag_set_by_cid_reference_in_html() {
    let message = crate::parse_message(b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/html\r\n\r\n<img src=cid:image>\r\n--x\r\nContent-Type: image/png\r\nContent-ID: <image>\r\n\r\ndata\r\n--x--\r\n");
    assert!(select_body(&message).attachments[0].inline);
}

#[test]
fn select_metadata_only_still_reports_size() {
    let message = crate::parse_message(b"Content-Type: application/octet-stream\r\n\r\nabc");
    let selected = select_body_with(
        &message,
        SelectOptions {
            include_attachment_bytes: false,
            ..SelectOptions::default()
        },
    );
    assert_eq!(selected.attachments[0].size, 3);
    assert!(selected.attachments[0].data.is_none());
}

#[test]
fn select_embedded_message_is_an_attachment_not_a_body() {
    let message =
        crate::parse_message(b"Content-Type: message/rfc822\r\n\r\nSubject: forwarded\r\n\r\nbody");
    let selected = select_body(&message);
    assert!(selected.text.is_none());
    assert_eq!(selected.attachments[0].content_type, "message/rfc822");
}

#[test]
fn select_embedded_attachment_bytes_are_the_original_octets() {
    let raw = b"Content-Type: message/rfc822\r\n\r\nSubject: forwarded\r\n\r\nbody";
    let selected = select_body(&crate::parse_message(raw));
    assert!(
        matches!(selected.attachments[0].data.as_ref(), Some(bytes) if bytes.as_ref() == b"Subject: forwarded\r\n\r\nbody")
    );
}

#[test]
fn select_metadata_only_does_not_decode_base64() {
    let message = crate::parse_message(
        b"Content-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n\r\nYWJj",
    );
    let selected = select_body_with(
        &message,
        SelectOptions {
            include_attachment_bytes: false,
            ..SelectOptions::default()
        },
    );
    assert_eq!(selected.attachments[0].size, 3);
    assert!(selected.attachments[0].data.is_none());
}

#[test]
fn select_alternative_discards_superseded_related_body_and_assets() {
    let message = crate::parse_message(
        b"Content-Type: multipart/alternative; boundary=a\r\n\r\n\
          --a\r\nContent-Type: multipart/related; boundary=r\r\n\r\n\
          --r\r\nContent-Type: text/html\r\n\r\nold\r\n\
          --r\r\nContent-Type: image/png\r\nContent-ID: <old>\r\n\r\nasset\r\n--r--\r\n\
          --a\r\nContent-Type: text/html\r\n\r\nnew\r\n--a--\r\n",
    );
    let selected = select_body(&message);
    assert_eq!(selected.html.as_deref(), Some("new"));
    assert!(selected.attachments.is_empty());
}

#[test]
fn select_alternative_in_related_resource_cannot_supply_body() {
    let message = crate::parse_message(
        b"Content-Type: multipart/related; boundary=r\r\n\r\n\
          --r\r\nContent-Type: text/html\r\n\r\nroot\r\n\
          --r\r\nContent-Type: multipart/alternative; boundary=a\r\n\r\n\
          --a\r\nContent-Type: text/plain\r\n\r\nresource\r\n--a--\r\n--r--\r\n",
    );
    let selected = select_body(&message);
    assert_eq!(selected.html.as_deref(), Some("root"));
    assert!(selected.text.is_none());
    assert_eq!(selected.attachments.len(), 1);
    assert_eq!(
        selected.attachments[0].data.as_deref(),
        Some(&b"resource"[..])
    );
}

#[test]
fn select_alternative_marked_attachment_keeps_its_text_out_of_body() {
    let message = crate::parse_message(
        b"Content-Type: multipart/mixed; boundary=m\r\n\r\n\
          --m\r\nContent-Type: multipart/alternative; boundary=a\r\n\
          Content-Disposition: attachment\r\n\r\n\
          --a\r\nContent-Type: text/plain\r\n\r\nfile\r\n--a--\r\n--m--\r\n",
    );
    let selected = select_body(&message);
    assert!(selected.text.is_none());
    assert_eq!(selected.attachments.len(), 1);
}

/// A multipart whose children are already rendered.
fn multipart(subtype: &str, headers: &str, children: &[&str]) -> String {
    // Each level needs its own boundary.
    let boundary = format!("b{}", children.concat().len());
    let mut out =
        format!("Content-Type: multipart/{subtype}; boundary={boundary}{headers}\r\n\r\n");
    for child in children {
        out.push_str(&format!("--{boundary}\r\n{child}\r\n"));
    }
    out.push_str(&format!("--{boundary}--\r\n"));
    out
}

/// The text, the HTML and the bytes of each attachment.
fn shown(message: &str) -> (Option<String>, Option<String>, Vec<String>) {
    let selected = select_body(&crate::parse_message(message.as_bytes()));
    let files = selected
        .attachments
        .iter()
        .map(|file| String::from_utf8_lossy(file.data.as_deref().unwrap()).into_owned())
        .collect();
    (selected.text, selected.html, files)
}

fn body(text: &str, html: &str, files: &[&str]) -> (Option<String>, Option<String>, Vec<String>) {
    (
        Some(text.to_owned()),
        Some(html.to_owned()),
        files.iter().map(ToString::to_string).collect(),
    )
}

const PLAIN: &str = "Content-Type: text/plain\r\n\r\nplain";
const HTML: &str = "Content-Type: text/html\r\n\r\nhtml";
const PDF: &str = "Content-Type: application/pdf\r\n\
                   Content-Disposition: attachment; filename=a.pdf\r\n\r\npdf";

#[test]
fn a_disposition_or_a_name_on_the_container_never_blanks_the_message() {
    for headers in [
        "\r\nContent-Disposition: attachment",
        "; name=\"mail.eml\"",
        "\r\nContent-Disposition: inline; filename=mail",
    ] {
        let message = multipart("alternative", headers, &[PLAIN, HTML]);
        assert_eq!(shown(&message), body("plain", "html", &[]), "{headers}");
    }
    let named = multipart("alternative", "; name=x", &[PLAIN, HTML]);
    let message = multipart("mixed", "", &[&named, PDF]);
    assert_eq!(shown(&message), body("plain", "html", &["pdf"]));
}

#[test]
fn a_file_in_an_alternative_that_supplies_no_body_is_kept() {
    let named = "Content-Type: application/pdf; name=a.pdf\r\n\r\npdf";
    let old = "Content-Type: text/html\r\n\r\nold";
    let logo = "Content-Type: image/png; name=logo.png\r\nContent-ID: <logo>\r\n\r\nlogo";
    for branch in [
        PDF.to_owned(),
        multipart("mixed", "", &[PDF]),
        multipart("mixed", "", &[named]),
    ] {
        for order in [[PLAIN, HTML, &branch], [&branch, PLAIN, HTML]] {
            let message = multipart("alternative", "", &order);
            assert_eq!(
                shown(&message),
                body("plain", "html", &["pdf"]),
                "{message}"
            );
        }
    }
    // A superseded version leaves the file beside it, not its own images.
    let superseded = multipart("mixed", "", &[&multipart("related", "", &[old, logo]), PDF]);
    let message = multipart("alternative", "", &[&superseded, PLAIN, HTML]);
    assert_eq!(shown(&message), body("plain", "html", &["pdf"]));
    let invite = "Content-Type: text/calendar; method=REQUEST; name=a.ics\r\n\r\ninvite";
    let message = multipart("alternative", "", &[PLAIN, HTML, invite]);
    assert_eq!(shown(&message), body("plain", "html", &[]));
}

/// A gateway's notice, itself an alternative, set before the original message.
#[test]
fn a_second_message_beside_the_first_becomes_an_attachment() {
    let notice = multipart(
        "alternative",
        "",
        &[
            "Content-Type: text/plain\r\n\r\nnotice",
            "Content-Type: text/html\r\n\r\n<p>notice",
        ],
    );
    let rich = multipart("mixed", "", &[HTML, PDF]);
    for (original, files) in [
        (multipart("alternative", "", &[PLAIN, HTML]), &["html"][..]),
        (
            multipart("alternative", "", &[PLAIN, &rich]),
            &["html", "pdf"],
        ),
        (multipart("alternative", "", &[PLAIN]), &["plain"]),
    ] {
        let message = multipart("mixed", "", &[&notice, &original]);
        assert_eq!(shown(&message), body("notice", "<p>notice", files));
    }
}

#[test]
fn a_nested_alternative_leaves_no_images_of_a_superseded_version() {
    let old = "Content-Type: text/html\r\n\r\nold";
    let image = "Content-Type: image/png\r\nContent-ID: <old>\r\n\r\nasset";
    let related = multipart("related", "", &[old, image]);
    let inner = multipart("alternative", "", &[PLAIN, &related]);
    let message = multipart("alternative", "", &[&inner, HTML]);
    assert_eq!(shown(&message), body("plain", "html", &[]));
}

#[test]
fn select_single_format_notice_stays_separate_from_the_original() {
    let original = multipart("alternative", "", &[PLAIN, HTML]);
    for (notice, expected_text, expected_html) in [
        ("Content-Type: text/plain\r\n\r\nnotice", Some("notice"), None),
        ("Content-Type: text/html\r\n\r\nnotice", None, Some("notice")),
    ] {
        let message = multipart("mixed", "", &[notice, &original]);
        let (text, html, files) = shown(&message);
        assert_eq!(text.as_deref(), expected_text);
        assert_eq!(html.as_deref(), expected_html);
        assert_eq!(files, ["html"]);
    }
}

#[test]
fn select_named_text_files_survive_an_alternative() {
    let csv = "Content-Type: text/csv; name=sales.csv\r\n\r\nsales";
    let message = multipart("alternative", "", &[PLAIN, HTML, csv]);
    assert_eq!(shown(&message), body("plain", "html", &["sales"]));
}

#[test]
fn select_plain_sibling_does_not_revive_superseded_related_html() {
    let old = "Content-Type: text/html\r\n\r\nold";
    let logo = "Content-Type: image/png\r\nContent-ID: <logo>\r\n\r\nlogo";
    let related = multipart("related", "", &[old, logo]);
    let mixed = multipart("mixed", "", &[PLAIN, &related, PDF]);
    let message = multipart("alternative", "", &[&mixed, HTML]);
    assert_eq!(shown(&message), body("plain", "html", &["pdf"]));
}
