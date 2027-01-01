use super::*;

#[test]
fn the_splice_keeps_every_untouched_octet_and_drops_whole_fields() {
    let raw = b"From: Me <me@example.test>\r\n\
To: old@example.test,\r\n\tsecond@example.test\r\n\
X-Custom: keep\r\n\
to: lower@example.test\r\n\
Subject: old\r\n\
Content-Type: multipart/related; type=\"text/html\";\r\n boundary=\"r\"\r\n\
\r\n\
--r\r\nbody: not a header\r\n\r\nline\r\n";
    let out = splice_headers(
        raw,
        &["To", "Subject", "Date"],
        &["To: new@example.test".to_string()],
    )
    .unwrap();
    let expected = b"From: Me <me@example.test>\r\n\
X-Custom: keep\r\n\
Content-Type: multipart/related; type=\"text/html\";\r\n boundary=\"r\"\r\n\
To: new@example.test\r\n\
\r\n\
--r\r\nbody: not a header\r\n\r\nline\r\n";
    assert_eq!(
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(expected)
    );
}

#[test]
fn the_splice_writes_crlf_headers_without_touching_a_bare_lf_body() {
    let out = splice_headers(
        b"Subject: a\nX: b\n\nline one\nline two\n",
        &["Subject"],
        &[],
    )
    .unwrap();
    assert_eq!(out, b"X: b\r\n\r\nline one\nline two\n");
}

#[test]
fn the_splice_accepts_a_header_only_message_and_refuses_an_ambiguous_block() {
    assert_eq!(
        splice_headers(b"Subject: a\r\nX: b", &["Subject"], &[]).unwrap(),
        b"X: b\r\n\r\n"
    );
    for raw in [
        &b" folded first\r\nX: b\r\n\r\n"[..],
        b"X: b\r\nthis is body text\r\n",
        b"\r\nbody only",
        // A lone CR ending the input is not a separator on a write path.
        b"Subject: a\r\n\r",
    ] {
        assert!(splice_headers(raw, &[], &[]).is_err(), "{raw:?}");
    }
}

fn pdf(name: &str, data: &[u8]) -> AttachmentInline {
    AttachmentInline {
        filename: name.to_owned(),
        mime: "application/pdf".to_owned(),
        data: bytes::Bytes::copy_from_slice(data),
        inline: false,
        content_id: None,
    }
}

fn logo(data: &[u8]) -> AttachmentInline {
    AttachmentInline {
        filename: "logo.png".to_owned(),
        mime: "image/png".to_owned(),
        inline: true,
        content_id: Some("logo@x".to_owned()),
        ..pdf("", data)
    }
}

fn text(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).into_owned()
}

/// What a client lists, to send back with its own changes.
fn listed(raw: &[u8]) -> Vec<AttachmentInline> {
    select_sections(&parse_message(raw))
        .attachments
        .into_iter()
        .map(|file| AttachmentInline {
            filename: file.filename.unwrap_or_default(),
            mime: file.content_type,
            data: match file.content {
                AttachmentContent::Bytes(data) => data,
                other => panic!("{other:?}"),
            },
            inline: file.inline,
            content_id: file.content_id,
        })
        .collect()
}

/// An older version, a picture inside its HTML, a file between two texts, and
/// a footer.
const RICH: &str = "From: a@x\r\nX-Label: keep\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n\
preamble\r\n--m\r\nContent-Type: multipart/alternative; boundary=a\r\n\r\n\
--a\r\nContent-Type: multipart/related; boundary=old\r\n\r\n\
--old\r\nContent-Type: text/html\r\n\r\nold\r\n\
--old\r\nContent-Type: image/gif\r\nContent-ID: <old@x>\r\n\r\nold picture\r\n--old--\r\n\
--a\r\nContent-Type: multipart/related; boundary=r\r\n\r\n\
--r\r\nContent-Type: text/html\r\n\r\n<img src=cid:logo@x>\r\n\
--r\r\nContent-Type: image/png; x=y\r\nContent-ID: <logo@x>\r\nContent-Location: logo.png\r\n\
Content-Disposition: inline; filename=logo.png; size=7\r\n\r\npicture\r\n--r--\r\n\
--a--\r\n\
--m\r\nContent-Type: text/csv; charset=iso-8859-1; name=a.csv\r\nContent-Description: d\r\n\r\na;b\r\n\
--m\r\nContent-Type: text/plain; format=flowed\r\n\r\nfooter\r\n--m--\r\nepilogue";

#[test]
fn adding_a_file_and_taking_it_out_again_changes_nothing_else() {
    let mut files = listed(RICH.as_bytes());
    assert_eq!(files.len(), 2);
    files.push(pdf("b.pdf", b"new"));
    let added = replace_files(RICH.as_bytes(), &files).unwrap();
    let expected = RICH.replace(
        "--m--\r\n",
        "--m\r\nContent-Type: application/pdf; name=\"b.pdf\"\r\n\
         Content-Disposition: attachment; filename=\"b.pdf\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\nbmV3\r\n--m--\r\n",
    );
    assert_eq!(text(&added), expected);
    files.pop();
    assert_eq!(text(&replace_files(&added, &files).unwrap()), RICH);
}

#[test]
fn a_file_that_goes_is_cut_from_its_place_alone() {
    let files = listed(RICH.as_bytes());
    let without_csv = replace_files(RICH.as_bytes(), &files[..1]).unwrap();
    let csv = "--m\r\nContent-Type: text/csv; charset=iso-8859-1; name=a.csv\r\n\
        Content-Description: d\r\n\r\na;b\r\n";
    assert_eq!(text(&without_csv), RICH.replace(csv, ""));
    // The picture of the version that was replaced is not listed, so it stays.
    let without_logo = text(&replace_files(RICH.as_bytes(), &files[1..]).unwrap());
    assert!(!without_logo.contains("Content-ID: <logo@x>"));
    assert!(without_logo.contains("Content-ID: <old@x>"));
    assert!(without_logo.contains("<img src=cid:logo@x>\r\n--r--"));
}

/// A client that resolves cid: inside the multipart/related alone still finds
/// the picture, and by its location too.
#[test]
fn another_picture_takes_the_slot_of_the_old_one() {
    let files = [logo(b"edited"), listed(RICH.as_bytes()).remove(1)];
    let edited = text(&replace_files(RICH.as_bytes(), &files).unwrap());
    let old = "Content-Disposition: inline; filename=logo.png; size=7\r\n\r\npicture\r\n";
    let new = "Content-Disposition: inline; filename=\"logo.png\"\r\n\
        Content-Transfer-Encoding: base64\r\n\r\nZWRpdGVk\r\n";
    assert_eq!(edited, RICH.replace(old, new));
}

/// Such a slot is inside a file, or it is the text of the message itself.
#[test]
fn a_picture_takes_no_slot_where_a_reader_would_not_look() {
    let part = "Content-Type: image/png; name=logo.png\r\nContent-ID: <logo@x>\r\n\
        Content-Disposition: inline\r\n\r\nold\r\n";
    let attached = format!(
        "From: a@x\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\n\r\nhi\r\n\
         --m\r\nContent-Type: multipart/related; boundary=r\r\nContent-Disposition: attachment\r\n\r\n\
         --r\r\n\r\nroot\r\n--r\r\n{part}--r--\r\n--m--\r\n"
    );
    let root = format!(
        "From: a@x\r\nContent-Type: multipart/related; boundary=r\r\n\r\n--r\r\n{part}--r--\r\n"
    );
    for stored in [attached, root] {
        let edited = replace_files(stored.as_bytes(), &[logo(b"new")]).unwrap();
        let message = parse_message(&edited);
        let PartBody::Multipart(children) = &message.root.body else {
            panic!("{}", text(&edited));
        };
        assert_eq!(
            children.last().unwrap().content_id.as_deref(),
            Some("logo@x")
        );
        assert_eq!(listed(&edited).last().unwrap().data, b"new"[..]);
    }
}

#[test]
fn of_two_files_with_the_same_bytes_the_named_one_stays() {
    let part =
        |name: &str| format!("--m\r\nContent-Type: application/pdf; name={name}\r\n\r\nsame\r\n");
    let stored = |parts: &str| {
        format!(
            "From: a@x\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\n\r\nhi\r\n{parts}--m--\r\n"
        )
    };
    let raw = stored(&(part("a.pdf") + &part("b.pdf")));
    for name in ["a.pdf", "b.pdf"] {
        let edited = replace_files(raw.as_bytes(), &[pdf(name, b"same")]).unwrap();
        assert_eq!(text(&edited), stored(&part(name)));
    }
}

/// The stored content becomes the first part as it is. Its last line break is
/// content, and a disposition on a root hides nothing, while on a part it would
/// make a file of the message.
#[test]
fn a_message_that_is_no_mixed_one_is_wrapped_whole() {
    let utf8 = AttachmentInline {
        content_id: Some("caf\u{e9}@x".to_owned()),
        ..logo(b"new")
    };
    for (entity, file, label) in [
        (
            "Content-Type: text/plain; charset=utf-8; format=flowed\r\n\r\nhello\r\n",
            pdf("b.pdf", b"new"),
            None,
        ),
        (
            "Content-Type: multipart/alternative; boundary=a\r\nContent-Disposition: attachment\r\n\
             \r\n--a\r\n\r\nplain\r\n--a\r\nContent-Type: text/html\r\n\r\nh\u{e9}\r\n--a--\r\n",
            pdf("b.pdf", b"new"),
            Some("8bit"),
        ),
        (
            "Content-Transfer-Encoding: binary\r\n\r\nhello",
            pdf("b.pdf", b"new"),
            Some("binary"),
        ),
        // The label of the stored root does not allow for this one.
        (
            "Content-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\n\r\nhi\r\n--m--\r\n",
            utf8,
            Some("8bit"),
        ),
    ] {
        let raw = format!("From: a@x\r\nX-Label: keep\r\nMIME-Version: 1.0\r\n{entity}");
        let edited = replace_files(raw.as_bytes(), &[file]).unwrap();
        let stored = entity.replace("Content-Disposition: attachment\r\n", "");
        assert!(text(&edited).contains(&stored), "{}", text(&edited));
        let message = parse_message(&edited);
        assert!(message.defects.is_empty());
        assert_eq!(message.headers.get("X-Label"), Some("keep"));
        assert_eq!(message.headers.get("Content-Transfer-Encoding"), label);
        let (now, before) = (
            select_sections(&message),
            select_sections(&parse_message(raw.as_bytes())),
        );
        assert_eq!(now.sections, before.sections);
        assert_eq!(now.attachments.len(), 1);
    }
}

/// A file can hold a whole copy of the draft it is attached to.
#[test]
fn a_new_file_with_the_stored_boundary_inside_survives() {
    let stored = "From: a@x\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n\
        --m\r\n\r\nhi\r\n--m--\r\n";
    let copy = AttachmentInline {
        mime: "message/rfc822".to_owned(),
        ..pdf("copy.eml", stored.as_bytes())
    };
    let edited = replace_files(stored.as_bytes(), std::slice::from_ref(&copy)).unwrap();
    // The stored content as it was, and the file.
    assert_eq!(text(&edited).matches("\r\n--m--\r\n").count(), 2);
    let files = listed(&edited);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].data, copy.data);
}

/// What cannot be cut is written again: a signature is broken by the edit, a
/// multipart in base64 has no lines to cut at, and nothing of a lone file is
/// left.
#[test]
fn a_structure_that_cannot_be_cut_is_written_again() {
    use base64::Engine;
    let inner =
        "--m\r\n\r\nhi\r\n--m\r\nContent-Type: application/pdf; name=a.pdf\r\n\r\nx\r\n--m--\r\n";
    let encoded = base64::engine::general_purpose::STANDARD.encode(inner);
    for stored in [
        format!(
            "From: a@x\r\nContent-Type: multipart/signed; boundary=s\r\n\r\n\
             --s\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n{inner}\
             --s\r\nContent-Type: application/pkcs7-signature\r\n\r\nsig\r\n--s--\r\n"
        ),
        format!(
            "From: a@x\r\nContent-Type: multipart/mixed; boundary=m\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n"
        ),
        "From: a@x\r\nContent-Type: application/pdf\r\n\r\nx".to_owned(),
    ] {
        let edited = replace_files(stored.as_bytes(), &[pdf("b.pdf", b"new")]).unwrap();
        let message = parse_message(&edited);
        assert!(message.defects.is_empty());
        assert_eq!(message.root.content_type.subtype, "mixed");
        assert!(!text(&edited).contains("multipart/signed"));
        let files = listed(&edited);
        assert_eq!(files.len(), 1, "{}", text(&edited));
        assert_eq!(files[0].filename, "b.pdf");
    }
}

/// Adding beside a signed entity leaves the signature valid.
#[test]
fn a_signed_entity_survives_a_new_file_beside_it() {
    let entity = "Content-Type: multipart/signed; micalg=sha-256; boundary=s\r\n\r\n\
        --s\r\n\r\nhi\r\n--s\r\nContent-Type: application/pkcs7-signature\r\n\r\nsig\r\n--s--\r\n";
    let raw = format!("From: a@x\r\n{entity}");
    let mut files = listed(raw.as_bytes());
    files.push(pdf("b.pdf", b"new"));
    let edited = replace_files(raw.as_bytes(), &files).unwrap();
    assert!(text(&edited).contains(entity));
}

/// A file keeps the role it had for its place: in a base64 container, below an
/// attached one, beside an HTML root, or as the whole message.
#[test]
fn files_stay_files_beside_another_body() {
    use base64::Engine;
    let inner = "--m\r\n\r\nhi\r\n--m\r\nContent-Type: text/csv; charset=x; name=a.csv\r\n\r\nx\r\n--m--\r\n";
    let encoded = base64::engine::general_purpose::STANDARD.encode(inner);
    let body = BodySection::compose(Some("new".to_owned()), None);
    for (entity, parts) in [
        (
            format!(
                "Content-Type: multipart/mixed; boundary=m\r\n\
                 Content-Transfer-Encoding: base64\r\n\r\n{encoded}"
            ),
            &["Content-Type: text/csv; charset=x; name=a.csv\r\n"][..],
        ),
        (
            "Content-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\n\
             Content-Type: multipart/digest; boundary=d\r\nContent-Disposition: attachment\r\n\r\n\
             --d\r\n\r\nSubject: s\r\n\r\nforward\r\n--d\r\nContent-Type: text/plain\r\n\r\nnote\r\n--d--\r\n--m--\r\n"
                .to_owned(),
            &[
                "Content-Type: message/rfc822\r\nContent-Disposition: attachment\r\n",
                "Content-Type: text/plain\r\nContent-Disposition: attachment\r\n",
            ],
        ),
        (
            "Content-Type: multipart/related; boundary=r\r\n\r\n--r\r\nContent-Type: text/html\r\n\r\nh\r\n\
             --r\r\nContent-Type: text/plain\r\nContent-ID: <c@x>\r\nContent-Disposition: inline\r\n\r\ncaption\r\n--r--\r\n"
                .to_owned(),
            &["Content-ID: <c@x>\r\nContent-Disposition: inline; filename=resource\r\n"],
        ),
        (
            "Content-Type: application/pdf; name=a.pdf\r\nContent-Description: d\r\n\r\nx\r\n".to_owned(),
            &["Content-Type: application/pdf; name=a.pdf\r\nContent-Description: d\r\n"],
        ),
    ] {
        let raw = format!("From: a@x\r\n{entity}");
        let edited = replace_body(raw.as_bytes(), &body, None).unwrap();
        for part in parts {
            assert!(text(&edited).contains(part), "{}", text(&edited));
        }
        let (before, now) = (listed(raw.as_bytes()), listed(&edited));
        let content = |files: &[AttachmentInline]| {
            files
                .iter()
                .map(|file| (file.data.clone(), file.inline, file.mime.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(content(&now), content(&before));
        let sections = select_sections(&parse_message(&edited)).sections;
        assert_eq!(sections, BodySection::compose(Some("new\r\n".to_owned()), None));
    }
    // Damage to the container is damage to the file in it.
    let damaged = format!(
        "From: a@x\r\nContent-Type: multipart/mixed; boundary=m\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n!{encoded}"
    );
    assert!(matches!(
        replace_body(damaged.as_bytes(), &body, None),
        Err(EditError::Stored(_))
    ));
}

/// The user corrects the charset of a file, which hydration does not give.
#[test]
fn a_file_with_other_stated_parameters_is_another_file() {
    let stored = b"From: a@x\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\n\r\nhi\r\n\
        --m\r\nContent-Type: text/csv; charset=ISO-8859-1; profile=A; name=a.csv\r\n\r\nx\r\n--m--\r\n";
    for (mime, kept) in [
        ("text/csv", true),
        ("text/csv; charset=iso-8859-1", true),
        ("text/csv; charset=utf-8", false),
        ("text/csv; profile=A", true),
        ("text/csv; profile=a", false),
    ] {
        let file = AttachmentInline {
            mime: mime.to_owned(),
            ..pdf("a.csv", b"x")
        };
        let edited = replace_files(stored, &[file]).unwrap();
        assert_eq!(edited == stored, kept, "{mime}");
        let stated = text(&edited).contains(&format!("Content-Type: {mime}; name="));
        assert_eq!(stated, !kept, "{mime}");
    }
}

/// Another body leaves the files no place of their own, so the list orders them.
#[test]
fn files_beside_another_body_follow_the_list() {
    let mut files = listed(RICH.as_bytes());
    files.insert(0, pdf("b.pdf", b"new"));
    files.swap(1, 2);
    let edited = replace_body(RICH.as_bytes(), &[], Some(&files)).unwrap();
    let names: Vec<_> = listed(&edited)
        .into_iter()
        .map(|file| file.filename)
        .collect();
    assert_eq!(names, ["b.pdf", "a.csv", "logo.png"]);
    assert!(text(&edited).contains("charset=iso-8859-1"));
    assert!(text(&edited).contains("Content-Location: logo.png"));
}

/// The last encoded line of the container ends in a soft break, and its line
/// break belongs to the delimiter after it.
#[test]
fn a_file_in_a_container_that_ends_in_a_soft_break_is_kept() {
    let raw = "From: a@x\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\n\
        Content-Type: multipart/mixed; boundary=i\r\n\
        Content-Transfer-Encoding: quoted-printable\r\n\r\n\
        --i\r\nContent-Type: text/csv; name=3Da.csv\r\n\r\nx\r\n--i--=\r\n--m--\r\n";
    let body = BodySection::compose(Some("new".to_owned()), None);
    let edited = replace_body(raw.as_bytes(), &body, None).unwrap();
    let files = listed(&edited);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].data.as_ref(), b"x");
}

#[test]
fn a_message_with_damaged_framing_is_refused() {
    let unclosed = "From: a@x\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\n\r\nhi";
    assert!(matches!(
        replace_files(unclosed.as_bytes(), &[pdf("b.pdf", b"new")]),
        Err(EditError::Stored(_))
    ));
}

/// A multipart without a boundary can hold a file, whichever version is shown.
/// Another body alone would drop it, and a list of files says what becomes of it.
#[test]
fn a_body_edit_drops_no_multipart_that_was_not_taken_apart() {
    let raw = "From: a@x\r\nContent-Type: multipart/alternative; boundary=m\r\n\r\n\
        --m\r\nContent-Type: multipart/mixed\r\n\r\nreport\r\n--m\r\n\r\nhi\r\n--m--\r\n";
    let body = BodySection::compose(Some("new".to_owned()), None);
    assert!(matches!(
        replace_body(raw.as_bytes(), &body, None),
        Err(EditError::Stored(_))
    ));
    let edited = replace_body(raw.as_bytes(), &body, Some(&[pdf("b.pdf", b"new")])).unwrap();
    let files = listed(&edited);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].filename, "b.pdf");
}

/// A client that keeps its own name for a picture saves the same list again and
/// again, and each time with other bytes.
#[test]
fn a_picture_under_an_unsafe_name_keeps_its_place() {
    let named = |data: &[u8]| AttachmentInline {
        filename: "pics/logo.png".to_owned(),
        ..logo(data)
    };
    let raw = RICH.replace("filename=logo.png", "filename=\"pics/logo.png\"");
    let edited = replace_files(raw.as_bytes(), &[named(b"new")]).unwrap();
    let edited = replace_files(&edited, &[named(b"newer")]).unwrap();
    assert!(
        text(&edited).contains("Content-Location: logo.png"),
        "{}",
        text(&edited)
    );
    assert_eq!(listed(&edited)[0].filename, "picslogo.png");
}

/// Two fields, or two authors, do not say whom the receipt request named.
#[test]
fn an_author_who_cannot_be_read_keeps_the_receipt_request() {
    let mut patch = DraftPatch::default();
    patch.from = Some(Some(Address::bare("new@x.test")));
    for (from, moved) in [
        ("From: a@x.test\r\n", true),
        ("From: a@x.test\r\nFrom:\r\n", false),
        ("From: a@x.test, b@x.test\r\n", false),
        ("", false),
    ] {
        let block = format!("{from}Disposition-Notification-To: a@x.test\r\n");
        let edit = FieldEdit::new(&HeaderMap::parse(block.as_bytes()), &patch);
        assert_eq!(edit.receipt_to.is_some(), moved, "{from}");
        assert_eq!(edit.drops(RECEIPT_REQUEST), moved, "{from}");
        assert!(edit.drops("sender"));
    }
}
