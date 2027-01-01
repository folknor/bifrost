use super::*;

#[test]
fn parse_plain_text_message_without_mime_version() {
    let message = parse_message(b"Subject: Test\r\n\r\nhello");
    assert_eq!(message.root.content_type.essence(), "text/plain");
    assert_eq!(message.root.text(), Some("hello".into()));
}

#[test]
fn parse_multipart_alternative_yields_two_leaves() {
    let message = parse_message(b"Content-Type: multipart/alternative; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nplain\r\n--x\r\nContent-Type: text/html\r\n\r\n<b>html</b>\r\n--x--\r\n");
    assert!(matches!(&message.root.body, PartBody::Multipart(parts) if parts.len() == 2));
}

#[test]
fn parse_nested_multipart_mixed_related_tree() {
    let message = parse_message(b"Content-Type: multipart/mixed; boundary=out\r\n\r\n--out\r\nContent-Type: multipart/related; boundary=in\r\n\r\n--in\r\nContent-Type: text/html\r\n\r\n<p>hi</p>\r\n--in\r\nContent-Type: image/png\r\n\r\npng\r\n--in--\r\n--out\r\nContent-Type: application/pdf\r\n\r\npdf\r\n--out--\r\n");
    let PartBody::Multipart(outer) = &message.root.body else {
        panic!("mixed root is a multipart");
    };
    assert_eq!(outer.len(), 2);
    assert!(matches!(&outer[0].body, PartBody::Multipart(inner) if inner.len() == 2));
    assert_eq!(outer[1].content_type.essence(), "application/pdf");
}

#[test]
fn parse_missing_close_delimiter_records_unclosed() {
    let message =
        parse_message(b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\n\r\nbody");
    assert!(message.defects.contains(&Defect::UnclosedMultipart));
}

#[test]
fn parse_discards_preamble_and_epilogue() {
    let parsed = parse_message(b"Content-Type: multipart/mixed; boundary=x\r\n\r\npreamble\r\n--x\r\nContent-Type: text/plain\r\n\r\nbody\r\n--x--\r\nepilogue");
    let PartBody::Multipart(parts) = &parsed.root.body else {
        panic!("mixed root is a multipart");
    };
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].text().as_deref(), Some("body"));
}

#[test]
fn encoded_word_shaped_boundary_frames_on_its_literal_first() {
    let header = "Content-Type: multipart/mixed; boundary=\"=?UTF-8?B?Yg==?=\"\r\n\r\n";
    // A decoy delimiter for the decoded spelling never wins over the literal.
    let literal = format!(
        "{header}--b\r\n\r\ndecoy\r\n--=?UTF-8?B?Yg==?=\r\n\r\nreal\r\n--=?UTF-8?B?Yg==?=--\r\n"
    );
    let parsed = parse_message(literal.as_bytes());
    let PartBody::Multipart(parts) = &parsed.root.body else {
        panic!("multipart");
    };
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].text().as_deref(), Some("real"));
    // A broken sender that delimited with the decoded spelling is recovered.
    let decoded = format!("{header}--b\r\n\r\nrecovered\r\n--b--\r\n");
    let parsed = parse_message(decoded.as_bytes());
    let PartBody::Multipart(parts) = &parsed.root.body else {
        panic!("multipart");
    };
    assert_eq!(parts[0].text().as_deref(), Some("recovered"));
    // A literal opener after the literal close delimiter frames nothing.
    let late = format!(
        "{header}--=?UTF-8?B?Yg==?=--\r\n--b\r\n\r\nrecovered\r\n--b--\r\n--=?UTF-8?B?Yg==?=\r\n"
    );
    let parsed = parse_message(late.as_bytes());
    let PartBody::Multipart(parts) = &parsed.root.body else {
        panic!("multipart");
    };
    assert_eq!(parts[0].text().as_deref(), Some("recovered"));
    // A malformed literal opener the lenient splitter would accept does not
    // block that recovery.
    let malformed =
        format!("{header}--=?UTF-8?B?Yg==?=-\r\npreamble\r\n--b\r\n\r\nrecovered\r\n--b--\r\n");
    let parsed = parse_message(malformed.as_bytes());
    let PartBody::Multipart(parts) = &parsed.root.body else {
        panic!("multipart");
    };
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].text().as_deref(), Some("recovered"));
}

#[test]
fn malformed_delimiter_lines_never_override_conforming_framing() {
    let header = "Content-Type: multipart/mixed; boundary=b\r\n\r\n";
    // A preamble `--b-` does not open a part, and `--b---` does not close the
    // multipart ahead of its real first part.
    let raw =
        format!("{header}--b-\r\n--b---\r\n--b\r\n\r\nreal\r\n--b \t\r\n\r\nsecond\r\n--b--\r\n");
    let parsed = parse_message(raw.as_bytes());
    let PartBody::Multipart(parts) = &parsed.root.body else {
        panic!("multipart");
    };
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].text().as_deref(), Some("real"));
    assert_eq!(parts[1].text().as_deref(), Some("second"));
    assert!(!parsed.defects.contains(&Defect::UnclosedMultipart));
    // The tree and the wire scan read the same framing from the same bytes.
    assert_eq!(
        crate::wire::split_body(raw.as_bytes(), b"b", crate::wire::Delimiters::Strict)
            .0
            .len(),
        2
    );
}

#[test]
fn malformed_delimiters_recover_content_when_nothing_conforms() {
    let header = "Content-Type: multipart/mixed; boundary=b\r\n\r\n";
    let raw = format!("{header}--b-\r\n\r\nshown\r\n--b---\r\n");
    let parsed = parse_message(raw.as_bytes());
    let PartBody::Multipart(parts) = &parsed.root.body else {
        panic!("multipart");
    };
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].text().as_deref(), Some("shown"));
    assert!(!parsed.defects.contains(&Defect::UnclosedMultipart));
}

#[test]
fn rfc2231_filename_that_spells_an_encoded_word_stays_literal() {
    let parsed = parse_message(
        b"Content-Type: application/octet-stream\r\n\
          Content-Disposition: attachment; filename*0*=''%3D%3FUTF-8%3FB%3F; filename*1*=Yg%3D%3D%3F%3D\r\n\r\nx",
    );
    assert_eq!(parsed.root.filename.as_deref(), Some("=?UTF-8?B?Yg==?="));
}

#[test]
fn parse_multipart_without_boundary_is_a_leaf() {
    let missing = parse_message(b"Content-Type: multipart/mixed\r\n\r\nbody");
    assert!(matches!(missing.root.body, PartBody::Leaf(_)));
    assert!(missing.defects.contains(&Defect::MissingBoundary));
}

#[test]
fn parse_depth_limit_stops_recursion() {
    let mut raw = b"Content-Type: multipart/mixed; boundary=b0\r\n\r\n".to_vec();
    for level in 1..6 {
        raw.extend_from_slice(
            format!(
                "--b{}\r\nContent-Type: multipart/mixed; boundary=b{level}\r\n\r\n",
                level - 1
            )
            .as_bytes(),
        );
    }
    raw.extend_from_slice(b"--b5\r\nContent-Type: text/plain\r\n\r\ndeep\r\n--b5--\r\n");
    let limits = MimeLimits {
        max_depth: 2,
        ..MimeLimits::default()
    };
    let parsed = parse_message_with_limits(&raw, limits);
    assert!(parsed.defects.contains(&Defect::DepthExceeded));
}

#[test]
fn parse_part_limit_stops_expansion() {
    let mut raw = b"Content-Type: multipart/mixed; boundary=x\r\n\r\n".to_vec();
    for index in 0..50 {
        raw.extend_from_slice(
            format!("--x\r\nContent-Type: text/plain\r\n\r\n{index}\r\n").as_bytes(),
        );
    }
    raw.extend_from_slice(b"--x--\r\n");
    let limits = MimeLimits {
        max_parts: 8,
        ..MimeLimits::default()
    };
    let parsed = parse_message_with_limits(&raw, limits);
    assert!(parsed.defects.contains(&Defect::PartCountExceeded));
    let PartBody::Multipart(parts) = &parsed.root.body else {
        panic!("mixed root is a multipart");
    };
    assert!(parts.len() < 50);
}

#[test]
fn parse_message_rfc822_is_embedded_not_flattened() {
    let parsed =
        parse_message(b"Content-Type: message/rfc822\r\n\r\nSubject: inner\r\n\r\ninner body");
    let PartBody::Embedded { raw, message } = &parsed.root.body else {
        panic!("message/rfc822 is embedded");
    };
    assert_eq!(raw.as_ref(), b"Subject: inner\r\n\r\ninner body");
    assert_eq!(message.headers.get("subject"), Some("inner"));
}

/// A chain of `message/rfc822` wrappers used to reset the depth budget at
/// every level, so nesting was bounded only by the input length: a stack
/// overflow on hostile mail. The embedded parse shares the enclosing budget.
#[test]
fn parse_nested_message_rfc822_chain_is_depth_bounded() {
    let mut raw = Vec::new();
    for _ in 0..64 {
        raw.extend_from_slice(b"Content-Type: message/rfc822\r\n\r\n");
    }
    raw.extend_from_slice(b"Subject: innermost\r\n\r\nbody");
    let limits = MimeLimits {
        max_depth: 4,
        ..MimeLimits::default()
    };
    let parsed = parse_message_with_limits(&raw, limits);
    assert!(parsed.defects.contains(&Defect::DepthExceeded));

    let mut depth = 0;
    let mut part = &parsed.root;
    while let PartBody::Embedded { message, .. } = &part.body {
        depth += 1;
        part = &message.root;
    }
    assert!(
        depth <= limits.max_depth,
        "nesting stayed inside the budget"
    );
}

#[test]
fn parse_accepts_bare_lf_line_endings() {
    let parsed = parse_message(
        b"Content-Type: multipart/mixed; boundary=x\n\n--x\nContent-Type: text/plain\n\nbody\n--x--\n",
    );
    let PartBody::Multipart(parts) = &parsed.root.body else {
        panic!("mixed root is a multipart");
    };
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].text().as_deref(), Some("body"));
}

#[test]
fn parse_unknown_encoding_forces_application_octet_stream() {
    let parsed = parse_message(
        b"Content-Type: text/plain\r\nContent-Transfer-Encoding: x-weird\r\n\r\nopaque",
    );
    assert_eq!(
        parsed.root.content_type.essence(),
        "application/octet-stream"
    );
    // RFC 2045 section 6.4 forces the media type; the DECLARED type must stay
    // recoverable for a faithful re-emit.
    assert_eq!(parsed.root.headers.get("Content-Type"), Some("text/plain"));
    assert!(parsed.defects.contains(&Defect::UnknownTransferEncoding));
}

#[test]
fn digest_child_without_content_type_defaults_to_message_rfc822() {
    let parsed = parse_message(b"Content-Type: multipart/digest; boundary=x\r\n\r\n--x\r\n\r\nSubject: forwarded\r\n\r\nbody\r\n--x--\r\n");
    let PartBody::Multipart(parts) = &parsed.root.body else {
        panic!("digest root is a multipart");
    };
    assert_eq!(parts[0].content_type.essence(), "message/rfc822");
    assert!(matches!(parts[0].body, PartBody::Embedded { .. }));
}

#[test]
fn filename_strips_path_separators() {
    let parsed = parse_message(
        b"Content-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"../../etc/passwd\"\r\n\r\n%PDF",
    );
    assert_eq!(parsed.root.filename.as_deref(), Some("....etcpasswd"));
}

#[test]
fn a_disposition_name_with_nothing_usable_gives_way_to_the_type_name() {
    for (name, expected) in [("/", "notes.txt"), ("./.", "notes.txt"), ("a", "a")] {
        let raw = format!(
            "Content-Type: text/plain; name=notes.txt\r\n\
             Content-Disposition: inline; filename=\"{name}\"\r\n\r\nx"
        );
        let parsed = parse_message(raw.as_bytes());
        assert_eq!(parsed.root.filename.as_deref(), Some(expected), "{name}");
    }
}

#[test]
fn charset_unknown_label_falls_back_to_windows1252() {
    let parsed = parse_message(b"Content-Type: text/plain; charset=x-nonsense\r\n\r\n\xe9");
    let mut defects = Vec::new();
    assert_eq!(
        parsed
            .root
            .text_with(&MimeLimits::default(), &mut defects)
            .as_deref(),
        Some("\u{e9}")
    );
    assert!(defects.contains(&Defect::UnknownCharset));
}

#[test]
fn text_over_limit_truncates_on_char_boundary() {
    let parsed = parse_message("Content-Type: text/plain; charset=utf-8\r\n\r\nææææ".as_bytes());
    let limits = MimeLimits {
        max_text_bytes: 3,
        ..MimeLimits::default()
    };
    let mut defects = Vec::new();
    // Three bytes lands mid-character; the cut must fall back to two.
    assert_eq!(
        parsed.root.text_with(&limits, &mut defects).as_deref(),
        Some("æ")
    );
    assert!(defects.contains(&Defect::TextTruncated));
}

#[test]
fn part_integrity_tracks_each_transfer_and_separator() {
    let raw = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n\
        --b\r\nContent-Transfer-Encoding: base64\r\n\r\nYQ==\r\n\
        --b\r\nContent-Transfer-Encoding: base64\r\n\r\nY*WI=\r\n\
        --b\r\nContent-Transfer-Encoding: base64\r\n\r\n====\r\n\
        --b\r\nContent-Transfer-Encoding: base64\r\n\r\n\
        --b\r\nContent-Transfer-Encoding: base64\r\n\
        --b\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n=ZZ\r\n\
        --b\r\n\r\n--b--\r\n";
    let message = parse_message(raw);
    let PartBody::Multipart(parts) = &message.root.body else {
        panic!()
    };
    assert!(message.root.defects.is_empty());
    assert_eq!(message.root.multipart_closed(), Some(true));
    assert_eq!(parts.len(), 7);
    assert_eq!(parts[0].transfer_outcome(), TransferOutcome::Whole);
    assert_eq!(parts[0].bytes().unwrap(), b"a");
    assert_eq!(parts[1].transfer_outcome(), TransferOutcome::Recovered);
    assert_eq!(parts[1].bytes().unwrap(), b"ab");
    assert_eq!(parts[2].transfer_outcome(), TransferOutcome::Lost);
    assert_eq!(parts[3].transfer_outcome(), TransferOutcome::Whole);
    assert!(parts[3].has_header_separator());
    assert!(!parts[4].has_header_separator());
    assert_eq!(parts[5].transfer_outcome(), TransferOutcome::Recovered);
    assert!(parts[6].has_header_separator());
    assert_eq!(
        message.defects,
        [
            Defect::MalformedBase64,
            Defect::MalformedBase64,
            Defect::MissingHeaderSeparator,
            Defect::MalformedQuotedPrintable,
        ]
    );
}

#[test]
fn part_integrity_classifies_padding_and_ambiguous_labels() {
    for (data, expected) in [
        ("YQ==", TransferOutcome::Whole),
        ("YWI=", TransferOutcome::Whole),
        ("YWI", TransferOutcome::Whole),
        ("YWJj", TransferOutcome::Whole),
        ("YWI==", TransferOutcome::Recovered),
        ("YW=I", TransferOutcome::Recovered),
        ("YWJjY", TransferOutcome::Recovered),
        ("Y", TransferOutcome::Lost),
        ("=", TransferOutcome::Lost),
        ("", TransferOutcome::Whole),
    ] {
        let raw = format!("Content-Transfer-Encoding: base64\n\n{data}");
        assert_eq!(
            parse_message(raw.as_bytes()).root.transfer_outcome(),
            expected,
            "{data}"
        );
    }
    let first = "Content-Transfer-Encoding: base64";
    let same = format!("{first}\nContent-Transfer-Encoding: BASE64\n\nYQ==");
    assert!(parse_message(same.as_bytes()).root.defects.is_empty());
    let conflict = format!("{first}\nContent-Transfer-Encoding: binary\n\nYQ==");
    let part = parse_message(conflict.as_bytes()).root;
    assert_eq!(part.defects, [Defect::ConflictingTransferEncoding]);
    assert_eq!(part.bytes().unwrap(), b"a");
    assert_eq!(part.transfer_outcome(), TransferOutcome::Recovered);
    let folded = format!("Subject: file\n {first}\n\nYQ==");
    let part = parse_message(folded.as_bytes()).root;
    assert_eq!(part.defects, [Defect::FoldedTransferEncoding]);
    assert_eq!(part.transfer_outcome(), TransferOutcome::Recovered);
}

#[test]
fn part_integrity_distinguishes_unclosed_container_and_input_limit() {
    let raw = b"Content-Type: multipart/mixed; boundary=b\n\n\
        --b\nContent-Type: multipart/mixed; boundary=i\n\n--i\n\nx\n\
        --b\n\nok\n--b--\n";
    let message = parse_message(raw);
    let PartBody::Multipart(parts) = &message.root.body else {
        panic!()
    };
    assert_eq!(message.root.multipart_closed(), Some(true));
    assert_eq!(parts[0].multipart_closed(), Some(false));
    assert_eq!(parts[1].multipart_closed(), None);
    assert_eq!(message.defects, [Defect::UnclosedMultipart]);
    let cut = parse_message_with_limits(
        raw,
        MimeLimits {
            max_input_bytes: raw.len() - 5,
            ..Default::default()
        },
    );
    assert_eq!(
        cut.root.defects,
        [Defect::Truncated, Defect::UnclosedMultipart]
    );
}

#[test]
fn part_integrity_opaque_forward_reserves_later_sibling_budget() {
    let raw = b"Content-Type: multipart/digest; boundary=b\n\n\
        --b\n\nContent-Type: multipart/mixed; boundary=i\n\n--i\n\nx\n\
        --b\nContent-Transfer-Encoding: x-unknown\n\ny\n--b--\n";
    let limits = MimeLimits {
        opaque_rfc822: true,
        max_parts: 3,
        ..Default::default()
    };
    let parsed = parse_message_with_limits(raw, limits);
    let PartBody::Multipart(parts) = &parsed.root.body else {
        panic!()
    };
    assert_eq!(parts.len(), 2);
    assert_eq!(
        parts[0].bytes().unwrap(),
        b"Content-Type: multipart/mixed; boundary=i\n\n--i\n\nx"
    );
    assert_eq!(parts[1].declared_content_type().essence(), "message/rfc822");
    assert_eq!(parts[1].content_type.essence(), "application/octet-stream");
    assert_eq!(parts[1].transfer_outcome(), TransferOutcome::Unsupported);
    assert_eq!(parsed.defects, [Defect::UnknownTransferEncoding]);
}

#[test]
fn part_integrity_split_bounds_storage_and_still_finds_close() {
    let body = format!("{}--b--\n", "--b\n".repeat(50_000));
    let (parts, closed) = split_multipart(body.as_bytes(), &["b".into()], 2);
    assert_eq!(parts.len(), 3);
    assert!(closed);
}

#[test]
fn part_integrity_uses_decoded_length_before_container_expansion() {
    for (body, outcome, closed) in [
        ("====", TransferOutcome::Lost, Some(false)),
        // Text without any delimiter is kept, not read as a multipart.
        ("YQ==!", TransferOutcome::Recovered, None),
    ] {
        let raw = format!(
            "Content-Type: multipart/mixed; boundary=b\nContent-Transfer-Encoding: base64\n\n{body}"
        );
        let parsed = parse_message(raw.as_bytes());
        assert_eq!(parsed.root.transfer_outcome(), outcome);
        assert_eq!(parsed.root.multipart_closed(), closed);
    }
}

/// The line break before a delimiter belongs to the delimiter, and it still ends
/// the line. Without one the text was cut, perhaps in an escape.
#[test]
fn a_soft_break_can_be_the_last_line_of_a_part() {
    let part = "Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n\
        Content-Transfer-Encoding: quoted-printable\r\n\r\nabc=";
    for (end, expected, defects) in [
        ("\r\n--b--\r\n", "abc", vec![]),
        ("\r\n", "abc", vec![Defect::UnclosedMultipart]),
        (
            "",
            "abc=",
            vec![Defect::UnclosedMultipart, Defect::MalformedQuotedPrintable],
        ),
    ] {
        let message = parse_message(format!("{part}{end}").as_bytes());
        let PartBody::Multipart(children) = &message.root.body else {
            panic!("{message:?}");
        };
        assert_eq!(children[0].text().as_deref(), Some(expected));
        assert_eq!(message.defects, defects);
    }
}
