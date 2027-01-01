use super::*;

#[test]
fn select_alternative_prefers_last_representation() {
    let message = crate::parse_message(b"Content-Type: multipart/alternative; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nplain\r\n--x\r\nContent-Type: text/html\r\n\r\n<b>html</b>\r\n--x--\r\n");
    let selected = select_body(&message);
    assert_eq!(selected.text.as_deref(), Some("plain"));
    assert_eq!(selected.html, documents(&["<b>html</b>"]));
}

/// The common "HTML with inline images" shape: the richest alternative is a
/// nested `multipart/related`, not a bare `text/html`. Skipping non-text
/// alternatives loses the HTML body AND its `cid:` assets entirely.
#[test]
fn select_alternative_recurses_into_a_nested_related_alternative() {
    let message = crate::parse_message(b"Content-Type: multipart/alternative; boundary=alt\r\n\r\n--alt\r\nContent-Type: text/plain\r\n\r\nplain\r\n--alt\r\nContent-Type: multipart/related; boundary=rel\r\n\r\n--rel\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:asset\">\r\n--rel\r\nContent-Type: image/png\r\nContent-ID: <asset>\r\n\r\ndata\r\n--rel--\r\n--alt--\r\n");
    let selected = select_body(&message);
    assert_eq!(selected.text.as_deref(), Some("plain"));
    assert_eq!(selected.html, documents(&["<img src=\"cid:asset\">"]));
    assert_eq!(selected.attachments.len(), 1);
    assert!(selected.attachments[0].inline);
}

/// A `cid:` reference fills in for an ABSENT disposition. An explicit `attachment` is the
/// sender's answer and the reference does not overrule it.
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
    assert_eq!(selected.html, documents(&["<img src=\"cid:asset\">"]));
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
    assert_eq!(selected.attachments[0].size, Some(3));
    assert_eq!(selected.attachments[0].content, AttachmentContent::Omitted);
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
    assert_eq!(
        bytes(&selected.attachments),
        ["Subject: forwarded\r\n\r\nbody"]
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
    assert_eq!(selected.attachments[0].size, Some(3));
    assert_eq!(selected.attachments[0].content, AttachmentContent::Omitted);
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
    assert_eq!(selected.html, documents(&["new"]));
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
    assert_eq!(selected.html, documents(&["root"]));
    assert!(selected.text.is_none());
    assert_eq!(bytes(&selected.attachments), ["resource"]);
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

type Shown = (Option<String>, Option<Vec<BodyPart>>, Vec<String>);

/// The text, the HTML and the bytes of each attachment.
fn shown(message: &str) -> Shown {
    let selected = select_body(&crate::parse_message(message.as_bytes()));
    (selected.text, selected.html, bytes(&selected.attachments))
}

fn bytes(files: &[DecodedAttachment]) -> Vec<String> {
    files
        .iter()
        .map(|file| match &file.content {
            AttachmentContent::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            other => panic!("{other:?}"),
        })
        .collect()
}

fn documents(html: &[&str]) -> Option<Vec<BodyPart>> {
    Some(
        html.iter()
            .map(|html| BodyPart::Html((*html).into()))
            .collect(),
    )
}

fn plain_part(text: &str) -> BodyPart {
    BodyPart::Plain(text.into())
}

fn html_part(html: &str) -> BodyPart {
    BodyPart::Html(html.into())
}

fn body(text: &str, html: &str, files: &[&str]) -> Shown {
    (
        Some(text.to_owned()),
        documents(&[html]),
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

const NOTICE: &str = "Content-Type: text/plain\r\n\r\nnotice";

/// A mail gateway's plain notice, then the original message.
#[test]
fn a_gateway_notice_and_the_original_are_one_body() {
    let original = multipart("alternative", "", &[PLAIN, HTML]);
    let message = multipart("mixed", "", &[NOTICE, &original, PDF]);
    assert_eq!(
        shown(&message),
        (
            Some("notice\nplain".into()),
            Some(vec![plain_part("notice"), html_part("html")]),
            vec!["pdf".into()]
        )
    );
    // A footer below the message, as mailing lists add it.
    let message = multipart("mixed", "", &[&original, NOTICE]);
    assert_eq!(
        shown(&message),
        (
            Some("plain\nnotice".into()),
            Some(vec![html_part("html"), plain_part("notice")]),
            vec![]
        )
    );
}

#[test]
fn two_alternatives_in_a_row_are_one_body() {
    let html_notice = "Content-Type: text/html\r\n\r\n<p>notice";
    let notice = multipart("alternative", "", &[NOTICE, html_notice]);
    let rich = multipart("mixed", "", &[HTML, PDF]);
    let original = multipart("alternative", "", &[PLAIN, &rich]);
    let message = multipart("mixed", "", &[&notice, &original]);
    assert_eq!(
        shown(&message),
        (
            Some("notice\nplain".into()),
            documents(&["<p>notice", "html"]),
            vec!["pdf".into()]
        )
    );
}

/// A partial plain text would pass for the whole message. The editor still
/// gets it, as the version of the one section it belongs to.
#[test]
fn a_section_without_plain_text_leaves_the_message_without() {
    let original = multipart("alternative", "", &[PLAIN, HTML]);
    let more = "Content-Type: text/html\r\n\r\nmore";
    let message = multipart("mixed", "", &[&original, more]);
    assert_eq!(
        shown(&message),
        (None, documents(&["html", "more"]), vec![])
    );
    let sections = select_sections(&crate::parse_message(message.as_bytes())).sections;
    assert_eq!(
        sections,
        [
            BodySection {
                text: Some("plain".into()),
                html: documents(&["html"])
            },
            BodySection {
                text: None,
                html: documents(&["more"])
            }
        ]
    );
}

#[test]
fn a_part_goes_where_the_version_that_owns_it_goes() {
    let image =
        |name: &str| format!("Content-Type: image/png\r\nContent-ID: <{name}>\r\n\r\n{name}");
    let (one, two) = (image("one"), image("two"));
    let old = "Content-Type: text/html\r\n\r\nold";
    let related = |root: &str, image: &str| multipart("related", "", &[root, image]);
    let mixed = |parts: &[&str]| multipart("mixed", "", parts);
    let alternative = |parts: &[&str]| multipart("alternative", "", parts);
    for (message, expected) in [
        (
            alternative(&[&mixed(&[PLAIN, PDF]), &related(HTML, &one)]),
            body("plain", "html", &["pdf", "one"]),
        ),
        (
            alternative(&[&related(&alternative(&[PLAIN, old]), &one), HTML]),
            body("plain", "html", &[]),
        ),
        (
            mixed(&[&related(old, &one), &related(HTML, &two)]),
            (
                None,
                documents(&["old", "html"]),
                vec!["one".into(), "two".into()],
            ),
        ),
        // The text stands in for a missing HTML version, chart included.
        (
            mixed(&[&related(PLAIN, &one), HTML]),
            (
                None,
                Some(vec![plain_part("plain"), html_part("html")]),
                vec!["one".into()],
            ),
        ),
        // The same where only the chosen HTML version still has the chart.
        (
            alternative(&[PLAIN, &mixed(&[&related(NOTICE, &one), HTML])]),
            (
                Some("plain".into()),
                Some(vec![plain_part("notice"), html_part("html")]),
                vec!["one".into()],
            ),
        ),
        // An image that both chosen versions own is listed once.
        (
            alternative(&[&mixed(&[&alternative(&[PLAIN, HTML]), &one])]),
            body("plain", "html", &["one"]),
        ),
        // Two sections, and an image owned by a plain version not shown.
        (
            mixed(&[&alternative(&[&mixed(&[PLAIN, &one]), old]), HTML]),
            (None, documents(&["old", "html"]), vec!["one".into()]),
        ),
        // With no body at all, the user still sees that there is something.
        (alternative(&[&one]), (None, None, vec!["one".into()])),
    ] {
        assert_eq!(shown(&message), expected, "{message}");
    }
}

#[test]
fn identical_files_are_listed_once_each() {
    let message = multipart("mixed", "", &[PLAIN, PDF, PDF]);
    assert_eq!(shown(&message).2, ["pdf", "pdf"]);
}

/// Many sections beside many images must not multiply.
#[test]
fn resources_are_held_once_for_all_sections_of_their_root() {
    let image = "Content-Type: image/png\r\nContent-ID: <a>\r\n\r\na";
    let message = multipart(
        "related",
        "",
        &[&multipart("mixed", "", &[HTML, HTML, HTML]), image, image],
    );
    let parsed = crate::parse_message(message.as_bytes());
    let content = root_content(&parsed, &damaged_parts(&parsed.root));
    let owned: usize = content
        .sections
        .iter()
        .filter_map(|section| section.html.as_ref())
        .map(|version| version.owned.len())
        .sum();
    assert_eq!(owned, 2);
    assert_eq!(content.html().unwrap().owned.len(), 2);
}

#[test]
fn undecodable_text_is_reported() {
    for (charset, expected) in [("utf-8", "A\u{fffd}B"), ("shift_jis", "A\u{fffd}B")] {
        let mut raw = format!("Content-Type: text/plain; charset={charset}\r\n\r\nA").into_bytes();
        raw.extend_from_slice(b"\xffB");
        let selected = select_body(&crate::parse_message(&raw));
        assert_eq!(selected.text.as_deref(), Some(expected), "{charset}");
        assert_eq!(selected.defects, [Defect::UndecodableText], "{charset}");
    }
}

#[test]
fn a_notice_that_spells_a_cid_makes_no_image_inline() {
    let notice = "Content-Type: text/plain\r\n\r\ncid:logo";
    let image = "Content-Type: image/png\r\nContent-ID: <logo>\r\n\r\nlogo";
    let message = multipart("mixed", "", &[notice, HTML, image]);
    let selected = select_body(&crate::parse_message(message.as_bytes()));
    assert!(!selected.attachments[0].inline);
}

/// Each form has the limit to itself, and all its parts share it.
#[test]
fn the_body_limit_bounds_each_form_as_a_whole() {
    let select = |message: &str, limit: usize| {
        select_body_with(
            &crate::parse_message(message.as_bytes()),
            SelectOptions {
                max_body_bytes: Some(limit),
                ..SelectOptions::default()
            },
        )
    };
    let long = "Content-Type: text/plain\r\n\r\n12345678";
    let short = "Content-Type: text/html\r\n\r\nH";
    let footer = "Content-Type: text/plain\r\n\r\nABCDE";
    let first = multipart("alternative", "", &[long, short]);
    let message = multipart("mixed", "", &[&first, footer]);
    let cut = select(&message, 10);
    assert_eq!(cut.text.as_deref(), Some("12345678\nA"));
    assert_eq!(cut.html, Some(vec![html_part("H"), plain_part("ABCDE")]));
    assert_eq!(cut.defects, [Defect::TextTruncated]);
    // The limit falls on the end of a part, and the next one is left out.
    let cut = select(&message, 8);
    assert_eq!(cut.text.as_deref(), Some("12345678"));
    assert_eq!(cut.defects, [Defect::TextTruncated]);
    assert_eq!(select(&message, 14).defects, []);
    // The HTML may be cut before the first HTML part.
    let message = multipart("mixed", "", &[long, HTML]);
    let cut = select(&message, 8);
    assert_eq!(cut.text, None);
    assert_eq!(cut.html, Some(vec![plain_part("12345678")]));
    assert_eq!(cut.defects, [Defect::TextTruncated]);
}

#[test]
fn an_editor_gets_the_text_past_the_display_limit() {
    let long = "x".repeat(MimeLimits::default().max_text_bytes + 1);
    let message = crate::parse_message(long_message(&long).as_bytes());
    assert_eq!(select_body(&message).defects, [Defect::TextTruncated]);
    let edited = select_sections(&message);
    assert_eq!(edited.sections[0].text.as_ref().unwrap().len(), long.len());
    assert!(edited.defects.is_empty());
}

fn long_message(text: &str) -> String {
    format!("Content-Type: text/plain\r\n\r\n{text}")
}

/// An editor learns of everything it would lose by writing the message back,
/// and is not stopped by damage to a version it does not keep.
#[test]
fn an_editor_learns_what_the_parser_lost() {
    let raw = b"Content-Type: text/plain\r\n\r\nabcdef";
    let limits = MimeLimits {
        max_input_bytes: raw.len() - 3,
        ..MimeLimits::default()
    };
    let cut = select_sections(&crate::parse_message_with_limits(raw, limits));
    assert_eq!(cut.defects, [Defect::Truncated]);

    let damaged = |ty: &str| {
        format!("Content-Type: {ty}\r\nContent-Transfer-Encoding: base64\r\n\r\nYWJj!YWJj")
    };
    let edited = |message: &str| select_sections(&crate::parse_message(message.as_bytes()));
    for part in [damaged("text/plain"), damaged("application/pdf")] {
        let message = multipart("mixed", "", &[HTML, &part]);
        assert_eq!(edited(&message).defects, [Defect::MalformedBase64]);
    }
    let message = multipart("alternative", "", &[&damaged("text/html"), HTML]);
    assert_eq!(edited(&message).defects, []);

    // The damage is on the multipart, and its child reads as whole.
    let container = "Content-Type: multipart/mixed; boundary=x\r\n\
        Content-Transfer-Encoding: base64\r\n\r\nLS14DQoN!CmFiYw0KLS14LS0NCg==";
    let selected = edited(container);
    assert_eq!(selected.sections[0].text.as_deref(), Some("abc"));
    assert_eq!(selected.defects, [Defect::MalformedBase64]);
    let message = multipart("alternative", "", &[container, PLAIN]);
    assert_eq!(edited(&message).defects, []);

    // Without a blank line, the text reads as a header and the body as empty.
    let headers_only = "Content-Type: text/plain\r\nPlease approve the invoice\r\n";
    assert!(
        edited(headers_only)
            .defects
            .contains(&Defect::MissingHeaderSeparator)
    );

    // A forwarded message goes back as the bytes it came in.
    let forwarded = "Content-Type: message/rfc822\r\n\r\n\
        Content-Type: multipart/mixed; boundary=open\r\n\r\n--open\r\n\r\nabc\r\n";
    let message = multipart("mixed", "", &[PLAIN, forwarded]);
    assert_eq!(edited(&message).defects, []);
}

/// One part shown in both forms reports what is wrong with it once.
#[test]
fn a_shared_part_reports_its_defects_once() {
    let notice = "Content-Type: text/plain; charset=nonsense\r\n\r\nnotice";
    let original = multipart("alternative", "", &[PLAIN, HTML]);
    let message = multipart("mixed", "", &[notice, &original]);
    let selected = select_body(&crate::parse_message(message.as_bytes()));
    assert_eq!(selected.defects, [Defect::UnknownCharset]);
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
    // The older version is the text followed by the old HTML, so the text
    // alone is no version of the message.
    let expected = (None, documents(&["html"]), vec!["pdf".to_owned()]);
    assert_eq!(shown(&message), expected);
}

/// The name and `damaged` of each listed file.
fn cut_files(message: &ParsedMessage) -> Vec<(String, bool)> {
    let list = |files: Vec<DecodedAttachment>| {
        files
            .into_iter()
            .map(|file| (file.filename.unwrap_or_default(), file.damaged))
            .collect::<Vec<_>>()
    };
    let files = list(select_body(message).attachments);
    assert_eq!(files, list(select_sections(message).attachments));
    files
}

fn file(name: &str) -> String {
    format!("Content-Type: application/pdf; name={name}\r\n\r\n{name}")
}

/// A multipart without its closing delimiter.
fn open(subtype: &str, children: &[&str]) -> String {
    let whole = multipart(subtype, "", children);
    let end = whole.rfind("--b").unwrap();
    whole[..end].to_owned()
}

/// A user who opens a file is warned about that file, and about no other.
#[test]
fn only_the_part_that_was_cut_is_damaged() {
    let (one, two, three) = (file("one"), file("two"), file("three"));
    let whole = multipart("mixed", "", &[&one, &two]);
    let inner = open("mixed", &[&one, &two]);
    let forward = format!("Content-Type: message/rfc822; name=mail\r\n\r\n{inner}");
    for (message, expected, incomplete) in [
        (
            open("mixed", &[&one, &two]),
            vec![("one", false), ("two", true)],
            true,
        ),
        // The damage inside the forward is there when the user opens it.
        (
            multipart("mixed", "", &[&one, &forward, &two]),
            vec![("one", false), ("mail", false), ("two", false)],
            false,
        ),
        (
            open("mixed", &[&one, &forward]),
            vec![("one", false), ("mail", true)],
            true,
        ),
        // The sender forgot to close the inner multipart.
        (
            multipart("mixed", "", &[&inner, &three]),
            vec![("one", false), ("two", true), ("three", false)],
            true,
        ),
        (
            open("mixed", &[&three, &whole]),
            vec![("three", false), ("one", false), ("two", false)],
            true,
        ),
    ] {
        let parsed = crate::parse_message(message.as_bytes());
        let files = cut_files(&parsed);
        let files: Vec<_> = files
            .iter()
            .map(|(name, cut)| (name.as_str(), *cut))
            .collect();
        assert_eq!(files, expected, "{message}");
        assert_eq!(select_body(&parsed).incomplete, incomplete, "{message}");
    }
}

#[test]
fn a_parser_limit_marks_the_part_it_hit() {
    let limited = |message: &str, limits: MimeLimits| {
        let parsed = crate::parse_message_with_limits(message.as_bytes(), limits);
        (cut_files(&parsed), select_body(&parsed).incomplete)
    };
    let (one, two) = (file("one"), file("two"));
    let named = |name: &str, cut: bool| (name.to_owned(), cut);

    // The input limit, in the only part and in the last of several.
    let max_input_bytes = one.len() - 1;
    let limits = MimeLimits {
        max_input_bytes,
        ..MimeLimits::default()
    };
    assert_eq!(limited(&one, limits), (vec![named("one", true)], true));
    let message = multipart("mixed", "", &[&one, &two]);
    let limits = MimeLimits {
        max_input_bytes: message.len() - 12,
        ..MimeLimits::default()
    };
    let expected = vec![named("one", false), named("two", true)];
    assert_eq!(limited(&message, limits), (expected, true));

    // Of three parts the last is left out, so the one before it is whole, even
    // without a closing delimiter.
    let message = open("mixed", &[&one, &two, &one]);
    let limits = MimeLimits {
        max_parts: 3,
        ..MimeLimits::default()
    };
    let expected = vec![named("one", false), named("two", false)];
    assert_eq!(limited(&message, limits), (expected, true));

    // The lost end of the header could name an encoding, for the part itself
    // and for each part inside.
    let long = format!("\r\nX-Long: {}", "x".repeat(200));
    let limits = MimeLimits {
        max_header_bytes: 200,
        ..MimeLimits::default()
    };
    let inner = multipart("mixed", &long, &[&one]);
    let message = multipart("mixed", "", &[&inner, &two]);
    let expected = vec![named("one", true), named("two", false)];
    assert_eq!(limited(&message, limits), (expected, true));
}

#[test]
fn a_text_loss_makes_the_body_incomplete() {
    let invalid = b"Content-Type: text/plain; charset=utf-8\r\n\r\nA\xffB";
    assert!(select_body(&crate::parse_message(invalid)).incomplete);
    let long = "x".repeat(MimeLimits::default().max_text_bytes + 1);
    assert!(select_body(&crate::parse_message(long_message(&long).as_bytes())).incomplete);
    // The characters can be the wrong ones, and a JMAP server says so too.
    let unknown = b"Content-Type: text/plain; charset=nonsense\r\n\r\nA";
    assert!(select_body(&crate::parse_message(unknown)).incomplete);
}

#[test]
fn an_image_is_inline_only_if_the_html_refers_to_it() {
    let image = |id: &str, disposition: &str| {
        format!("Content-Type: image/png\r\nContent-ID: <{id}>{disposition}\r\n\r\n{id}")
    };
    let inline = |html: &str, files: &[String]| {
        let html = format!("Content-Type: text/html\r\n\r\n{html}");
        let mut parts = vec![html.as_str()];
        parts.extend(files.iter().map(String::as_str));
        let message = multipart("related", "", &parts);
        let message = crate::parse_message(message.as_bytes());
        let flags = |files: Vec<DecodedAttachment>| {
            files.iter().map(|file| file.inline).collect::<Vec<_>>()
        };
        let found = flags(select_body(&message).attachments);
        assert_eq!(found, flags(select_sections(&message).attachments));
        found
    };
    let files = [image("logo", ""), image("logo-large", "")];
    assert_eq!(
        inline("<img src=\"cid:logo-large\">", &files),
        [false, true]
    );
    // The reference is to the attached file, so nothing shows the other one.
    let attached = "\r\nContent-Disposition: attachment";
    let files = [image("logo@corp", attached), image("logo%40corp", "")];
    assert_eq!(
        inline("<img src=\"cid:logo%40corp\">", &files),
        [false, false]
    );
}

/// Moves the bytes of every leaf out, and names it by them.
fn externalize(part: &mut MimePart) {
    match &mut part.body {
        PartBody::Leaf(bytes) => {
            part.body = PartBody::External {
                id: String::from_utf8(bytes.clone()).unwrap(),
                size: Some(bytes.len() as u64),
            };
        }
        PartBody::Multipart(children) => children.iter_mut().for_each(externalize),
        _ => {}
    }
}

type Missing = fn(&mut ParsedMessage) -> Vec<&mut MimePart>;

/// Loads what is missing, except the parts in `lost`. Returns what it asked for.
fn load(message: &mut ParsedMessage, missing: Missing, lost: &[&str]) -> Vec<String> {
    let mut asked = Vec::new();
    loop {
        let parts = missing(message);
        if parts.is_empty() {
            return asked;
        }
        for part in parts {
            let PartBody::External { id, .. } = &part.body else {
                panic!("{part:?}");
            };
            asked.push(id.clone());
            part.body = if lost.contains(&id.as_str()) {
                PartBody::Unavailable
            } else {
                PartBody::Leaf(id.clone().into_bytes())
            };
        }
    }
}

/// The name of each listed file, its bytes or its id, and whether it is inline.
fn listed(files: &[DecodedAttachment]) -> Vec<(String, bool)> {
    files
        .iter()
        .map(|file| {
            let name = match &file.content {
                AttachmentContent::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                AttachmentContent::External(id) => id.clone(),
                AttachmentContent::Omitted => panic!("{file:?}"),
            };
            (name, file.inline)
        })
        .collect()
}

#[test]
fn where_the_bytes_are_does_not_change_the_selection() {
    let image =
        |name: &str| format!("Content-Type: image/png\r\nContent-ID: <{name}>\r\n\r\n{name}");
    let (one, two) = (image("one"), image("two"));
    let old = "Content-Type: text/html\r\n\r\nold";
    let shows_two = "Content-Type: text/html\r\n\r\n<img src=cid:two>";
    let invite = "Content-Type: text/calendar; name=a.ics\r\n\r\ninvite";
    let old = multipart("related", "", &[old, &one]);
    let new = multipart("related", "", &[shows_two, &two]);
    let original = multipart("alternative", "", &[PLAIN, &old, &new, invite]);
    for message in [
        original.clone(),
        multipart("mixed", "", &[NOTICE, &original, PDF]),
        multipart("mixed", "", &[&original, HTML]),
    ] {
        let inside = crate::parse_message(message.as_bytes());
        let mut outside = inside.clone();
        externalize(&mut outside.root);

        let mut read = outside.clone();
        let asked = load(&mut read, missing_body_mut, &[]);
        assert!(!asked.contains(&"old".to_owned()), "{asked:?}");
        let (expected, found) = (select_body(&inside), select_body(&read));
        assert_eq!(found.text, expected.text);
        assert_eq!(found.html, expected.html);
        assert_eq!(listed(&found.attachments), listed(&expected.attachments));
        assert!(listed(&found.attachments).contains(&("two".into(), true)));
        assert!(!found.incomplete);

        load(&mut outside, missing_sections_mut, &[]);
        let (expected, found) = (select_sections(&inside), select_sections(&outside));
        assert_eq!(found.sections, expected.sections);
        assert_eq!(listed(&found.attachments), listed(&expected.attachments));
        assert_eq!(found.defects, []);
    }
}

/// A plain version that no reader is shown is text an editor writes back.
#[test]
fn only_the_editor_asks_for_a_version_that_is_not_shown() {
    let original = multipart("alternative", "", &[PLAIN, HTML]);
    let more = "Content-Type: text/html\r\n\r\nmore";
    let message = multipart("mixed", "", &[&original, more]);
    let mut message = crate::parse_message(message.as_bytes());
    externalize(&mut message.root);
    let reader = load(&mut message.clone(), missing_body_mut, &[]);
    assert_eq!(reader, ["html", "more"]);
    let editor = load(&mut message, missing_sections_mut, &[]);
    assert_eq!(editor, ["plain", "html", "more"]);
}

#[test]
fn an_older_version_takes_the_place_of_one_that_is_lost() {
    let old = "Content-Type: text/html\r\n\r\nold";
    let logo = "Content-Type: image/png\r\nContent-ID: <logo>\r\n\r\nlogo";
    let related = multipart("related", "", &[old, logo]);
    let message = multipart("alternative", "", &[PLAIN, &related, HTML]);
    let mut message = crate::parse_message(message.as_bytes());
    externalize(&mut message.root);
    let asked = load(&mut message, missing_body_mut, &["html"]);
    assert_eq!(asked, ["plain", "html", "old"]);
    let selected = select_body(&message);
    assert_eq!(selected.html, documents(&["old"]));
    assert_eq!(listed(&selected.attachments), [("logo".to_owned(), false)]);
}

#[test]
fn text_that_was_not_loaded_is_reported_and_never_empty() {
    let message = multipart("mixed", "", &[NOTICE, HTML]);
    let mut message = crate::parse_message(message.as_bytes());
    let PartBody::Multipart(children) = &mut message.root.body else {
        panic!("{message:?}");
    };
    externalize(&mut children[1]);
    let selected = select_body(&message);
    assert_eq!(selected.html, Some(vec![plain_part("notice")]));
    assert_eq!(selected.defects, [Defect::MissingBody]);
    assert!(selected.incomplete);

    externalize(&mut message.root);
    let selected = select_body(&message);
    assert_eq!((selected.text, selected.html), (None, None));
    assert_eq!(select_sections(&message).defects, [Defect::MissingBody]);
}

/// The bytes of each listed file with its `damaged`, and `incomplete`.
fn warnings(message: &str) -> (Vec<(String, bool)>, bool) {
    let selected = select_body(&crate::parse_message(message.as_bytes()));
    let damaged = selected.attachments.iter().map(|file| file.damaged);
    let files = bytes(&selected.attachments)
        .into_iter()
        .zip(damaged)
        .collect();
    (files, selected.incomplete)
}

fn encoded(ty: &str, encoding: &str, body: &str) -> String {
    format!("Content-Type: {ty}\r\nContent-Transfer-Encoding: {encoding}\r\n\r\n{body}")
}

/// An empty or garbled file must not look like the one the sender attached, and
/// the file beside it is fine.
#[test]
fn a_file_with_a_doubtful_encoding_is_damaged() {
    let pdf = "application/pdf; name=a.pdf";
    let two = "Content-Type: application/pdf\r\nContent-Transfer-Encoding: 7bit\r\n\
        Content-Transfer-Encoding: base64\r\n\r\nYWJj";
    for (part, content, damaged) in [
        (encoded(pdf, "base64", "A"), "", true),
        (encoded(pdf, "base64", "YWJj!YWJj"), "abcabc", true),
        (encoded(pdf, "x-vendor", "YWJj"), "YWJj", true),
        (two.to_owned(), "YWJj", true),
        // The content went to the header, as it has no blank line before it.
        (
            "Content-Type: application/pdf\r\nJVBERi0x".to_owned(),
            "",
            true,
        ),
        // These are whole, or keep all that the sender wrote.
        (encoded(pdf, "base64", ""), "", false),
        (encoded(pdf, "base64", "YWJj"), "abc", false),
        (encoded(pdf, "quoted-printable", "?id=x"), "?id=x", false),
        ("Content-Type: application/pdf\r\n".to_owned(), "", false),
        (
            "Content-Type: application/pdf\r\nContent-Transfer-Encoding: 7bit\r\n\
             Content-Transfer-Encoding: 8bit\r\n\r\nabc"
                .to_owned(),
            "abc",
            false,
        ),
    ] {
        let message = multipart("mixed", "", &[PLAIN, &part, PDF]);
        let files = vec![(content.to_owned(), damaged), ("pdf".to_owned(), false)];
        assert_eq!(warnings(&message), (files, damaged), "{message}");
    }
}

/// A file was read from the bytes of every multipart around it.
#[test]
fn a_doubtful_container_puts_what_is_inside_in_doubt() {
    let labels = "\r\nContent-Transfer-Encoding: 7bit\r\nContent-Transfer-Encoding: base64";
    let inner = multipart("mixed", labels, &[PDF]);
    let message = multipart("mixed", "", &[PLAIN, &inner, PDF]);
    let files = vec![("pdf".to_owned(), true), ("pdf".to_owned(), false)];
    assert_eq!(warnings(&message), (files, true));
    // It could have held a file, even if nothing of it is shown.
    let old = multipart("mixed", labels, &[PLAIN]);
    let message = multipart("alternative", "", &[&old, PLAIN, HTML]);
    assert_eq!(warnings(&message), (vec![], true));
}

#[test]
fn text_with_a_doubtful_encoding_makes_the_body_incomplete() {
    for (encoding, body, incomplete) in [
        ("base64", "A", true),
        ("base64", "UGF5!IDEwMA==", true),
        ("x-vendor", "hi", true),
        ("quoted-printable", "https://lists.example/?id=x", false),
    ] {
        let part = encoded("text/plain", encoding, body);
        assert_eq!(warnings(&part).1, incomplete, "{part}");
        // A version that a newer one replaced is text nobody is shown.
        let message = multipart("alternative", "", &[&part, PLAIN, HTML]);
        assert!(!warnings(&message).1, "{message}");
    }
}

/// It can hold a file, so the user gets to see that it is there.
#[test]
fn a_multipart_that_was_not_taken_apart_stays_as_a_file() {
    let content = "--a\r\n\r\nreport\r\n--a--";
    for (header, damaged) in [
        ("multipart/mixed", false),
        ("multipart/mixed; boundary=other", false),
        ("multipart/mixed\r\nContent-Disposition: inline", false),
        ("multipart/mixed\r\nContent-ID: <x>", false),
        (
            "multipart/mixed; boundary=a\r\nContent-Transfer-Encoding: x-vendor",
            true,
        ),
    ] {
        let part = format!("Content-Type: {header}\r\n\r\n{content}");
        let html = "Content-Type: text/html\r\n\r\n<img src=cid:x>";
        for message in [
            part.clone(),
            multipart("alternative", "", &[PLAIN, &part]),
            multipart("alternative", "", &[&part, html]),
        ] {
            let expected = (vec![(content.to_owned(), damaged)], true);
            assert_eq!(warnings(&message), expected, "{message}");
            let selected = select_body(&crate::parse_message(message.as_bytes()));
            assert!(!selected.attachments[0].inline, "{message}");
        }
    }
    // There is nothing in this one to miss.
    assert!(!warnings("Content-Type: multipart/mixed\r\n\r\n").1);
}

/// A part whose text did not survive.
fn lost(ty: &str) -> String {
    encoded(ty, "base64", "A")
}

fn picture(name: &str) -> String {
    format!("Content-Type: image/png\r\nContent-ID: <{name}>\r\n\r\n{name}")
}

/// An HTML reader sees the plain text with a warning, and no blank mail.
#[test]
fn a_whole_older_version_stands_in_for_a_lost_one() {
    let (html, plain) = (lost("text/html"), lost("text/plain"));
    let old = "Content-Type: text/html\r\n\r\nold";
    let blank = |ty: &str| format!("Content-Type: {ty}\r\n\r\n");
    let (blank_plain, blank_html) = (blank("text/plain"), blank("text/html"));
    let alternative = |parts: &[&str]| multipart("alternative", "", parts);
    let mixed = |parts: &[&str]| multipart("mixed", "", parts);
    let text = |text: &str| Some(text.to_owned());
    let cut = open("alternative", &[PLAIN, "Content-Type: text/html\r\n\r\n"]);
    let sender_blank = alternative(&[PLAIN, &blank_html]);
    for (message, expected, incomplete) in [
        (alternative(&[PLAIN, &html]), (text("plain"), None), true),
        (cut, (text("plain"), None), true),
        (
            alternative(&[PLAIN, old, &html]),
            (text("plain"), documents(&["old"])),
            true,
        ),
        (
            alternative(&[&plain, HTML]),
            (None, documents(&["html"])),
            true,
        ),
        // A footer is not the message.
        (
            alternative(&[PLAIN, &mixed(&[&html, old])]),
            (text("plain"), None),
            true,
        ),
        (
            mixed(&[&alternative(&[PLAIN, &html]), HTML]),
            (None, Some(vec![plain_part("plain"), html_part("html")])),
            true,
        ),
        // Blank text beside HTML is common in advertising, and no stand-in.
        (
            alternative(&[&blank_plain, &mixed(&[&html, old])]),
            (text(""), documents(&["", "old"])),
            true,
        ),
        (
            alternative(&[PLAIN, &blank_html, &html]),
            (text("plain"), None),
            true,
        ),
        // The blank plain version is newer, and it is not the one that is lost.
        (
            alternative(&[PLAIN, &blank_plain, &html]),
            (text(""), documents(&[""])),
            true,
        ),
        // White space in UTF-16.
        (
            alternative(&[
                PLAIN,
                &encoded("text/html; charset=utf-16le", "base64", "IAA=!"),
            ]),
            (text("plain"), None),
            true,
        ),
        // Nothing is lost here: the sender wrote it like that.
        (sender_blank, (text("plain"), documents(&[""])), false),
        // Most of it is there.
        (
            alternative(&[PLAIN, &encoded("text/html", "base64", "YWJj!")]),
            (text("plain"), documents(&["abc"])),
            true,
        ),
        // With nothing else to show, the loss stays what it was.
        (html.clone(), (None, documents(&[""])), true),
    ] {
        let selected = select_body(&crate::parse_message(message.as_bytes()));
        assert_eq!((selected.text, selected.html), expected, "{message}");
        assert_eq!(selected.incomplete, incomplete, "{message}");
    }
}

/// The warning and the pictures of a lost version last until a newer version of
/// the same form replaces it, whatever is between them.
#[test]
fn a_lost_version_is_remembered_until_it_is_replaced() {
    let html = lost("text/html");
    let (one, two) = (picture("one"), picture("two"));
    let newer = "Content-Type: text/plain\r\n\r\nnewer";
    let alternative = |parts: &[&str]| multipart("alternative", "", parts);
    let related = |root: &str, image: &str| multipart("related", "", &[root, image]);
    let inside = alternative(&[PLAIN, &related(&html, &one)]);
    let around = related(&alternative(&[PLAIN, &html]), &one);
    let old = related("Content-Type: text/html\r\n\r\n<img src=cid:one>", &two);
    for (message, files, incomplete) in [
        (inside.clone(), vec!["one"], true),
        (around.clone(), vec!["one"], true),
        (alternative(&[&inside, HTML]), vec![], false),
        (alternative(&[&around, HTML]), vec![], false),
        (alternative(&[&inside, newer]), vec!["one"], true),
        (alternative(&[&around, newer]), vec!["one"], true),
        (
            multipart("mixed", "", &[HTML, &inside, NOTICE]),
            vec!["one"],
            true,
        ),
        // The pictures of both, since either can be what the old one shows.
        (
            alternative(&[&old, &related(&html, &one)]),
            vec!["two", "one"],
            true,
        ),
        // Only the newest lost version counts, as if it were not lost.
        (
            alternative(&[PLAIN, &related(&html, &two), &related(&html, &one)]),
            vec!["one"],
            true,
        ),
    ] {
        let parsed = crate::parse_message(message.as_bytes());
        let selected = select_body(&parsed);
        assert_eq!(bytes(&selected.attachments), files, "{message}");
        assert_eq!(selected.incomplete, incomplete, "{message}");
        // An editor must not write the rest back as if it were all.
        let edited = select_sections(&parsed);
        assert_eq!(bytes(&edited.attachments), files, "{message}");
        let refused = if incomplete {
            vec![Defect::MalformedBase64]
        } else {
            vec![]
        };
        assert_eq!(edited.defects, refused, "{message}");
        assert_eq!(read_sections(&parsed).1, refused, "{message}");
    }
}

#[test]
fn a_part_that_cannot_be_had_is_reported_and_not_listed() {
    let message = multipart("mixed", "", &[PLAIN, NOTICE, PDF]);
    let mut message = crate::parse_message(message.as_bytes());
    let PartBody::Multipart(children) = &mut message.root.body else {
        panic!("{message:?}");
    };
    children[2].body = PartBody::Unavailable;
    let selected = select_body(&message);
    assert!(selected.attachments.is_empty() && selected.incomplete);
    assert_eq!(selected.defects, []);

    let PartBody::Multipart(children) = &mut message.root.body else {
        panic!("{message:?}");
    };
    children[0].body = PartBody::Unavailable;
    let selected = select_body(&message);
    assert_eq!(selected.text.as_deref(), Some("notice"));
    assert!(selected.attachments.is_empty() && selected.incomplete);
    assert_eq!(selected.defects, [Defect::MissingBody]);

    let message = multipart("alternative", "", &[PLAIN, HTML]);
    let mut message = crate::parse_message(message.as_bytes());
    externalize(&mut message.root);
    let asked = load(&mut message, missing_sections_mut, &["html"]);
    assert_eq!(asked, ["plain", "html"]);
    assert_eq!(select_body(&message).defects, [Defect::MissingBody]);
    let edited = select_sections(&message);
    assert_eq!(edited.sections[0].text.as_deref(), Some("plain"));
    assert_eq!(edited.defects, [Defect::MissingBody]);
}
