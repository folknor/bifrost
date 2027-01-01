use super::*;

#[test]
fn transfer_base64_tolerates_missing_padding() {
    assert_eq!(
        decode_transfer(TransferEncoding::Base64, b"SGVsbG8", false, &mut Vec::new()).as_ref(),
        b"Hello"
    );
}

#[test]
fn transfer_base64_skips_non_alphabet_bytes() {
    let mut defects = Vec::new();
    assert_eq!(
        decode_transfer(
            TransferEncoding::Base64,
            b"SGVs\r\nbG8=\n*!",
            false,
            &mut defects
        )
        .as_ref(),
        b"Hello"
    );
    assert!(defects.contains(&Defect::MalformedBase64));
}

/// A stray character used to cost the WHOLE payload: the decoder padded to a
/// multiple of four and then let a strict decode fail into an empty vector.
#[test]
fn transfer_base64_keeps_the_payload_when_a_group_is_short() {
    let mut defects = Vec::new();
    assert_eq!(
        decode_transfer(
            TransferEncoding::Base64,
            b"SGVsbG8gd29ybGQhI",
            false,
            &mut defects
        )
        .as_ref(),
        b"Hello world!"
    );
    assert!(defects.contains(&Defect::MalformedBase64));
}

#[test]
fn transfer_quoted_printable_soft_line_breaks() {
    assert_eq!(
        decode_transfer(
            TransferEncoding::QuotedPrintable,
            b"hel=\r\nlo",
            false,
            &mut Vec::new()
        )
        .as_ref(),
        b"hello"
    );
    assert_eq!(
        decode_transfer(
            TransferEncoding::QuotedPrintable,
            b"hel=\nlo",
            false,
            &mut Vec::new()
        )
        .as_ref(),
        b"hello"
    );
}

#[test]
fn quoted_printable_keeps_space_before_soft_crlf() {
    let mut defects = Vec::new();
    let decoded = decode_quoted_printable(b"hos =\r\noss!", false, &mut defects);
    assert_eq!(decoded, b"hos oss!");
    assert!(defects.is_empty());
}

#[test]
fn quoted_printable_keeps_whitespace_before_soft_lf_even_at_a_hard_break() {
    let mut defects = Vec::new();
    let decoded = decode_quoted_printable(b"a \t=\n \t\nb", false, &mut defects);
    assert_eq!(decoded, b"a \t\nb");
    assert!(defects.is_empty());
}

#[test]
fn transfer_quoted_printable_strips_trailing_whitespace() {
    assert_eq!(
        decode_transfer(
            TransferEncoding::QuotedPrintable,
            b"line one  \t\r\nline=20two",
            false,
            &mut Vec::new()
        )
        .as_ref(),
        b"line one\r\nline two"
    );
}

#[test]
fn transfer_quoted_printable_malformed_escape_is_literal() {
    let mut defects = Vec::new();
    assert_eq!(
        decode_transfer(
            TransferEncoding::QuotedPrintable,
            b"a=ZZb",
            false,
            &mut defects
        )
        .as_ref(),
        b"a=ZZb"
    );
    assert!(defects.contains(&Defect::MalformedQuotedPrintable));
}

#[test]
fn transfer_unknown_encoding_passes_through_with_defect() {
    let mut defects = Vec::new();
    assert_eq!(
        decode_transfer(
            TransferEncoding::from_token("x-gzip64"),
            b"opaque",
            false,
            &mut defects
        )
        .as_ref(),
        b"opaque"
    );
    assert!(defects.contains(&Defect::UnknownTransferEncoding));
}

fn quoted_printable(body: &[u8], ended: bool) -> (String, bool) {
    let mut defects = Vec::new();
    let decoded = decode_quoted_printable(body, ended, &mut defects);
    (String::from_utf8(decoded).unwrap(), !defects.is_empty())
}

/// A relay that pads lines must not split an amount in two.
#[test]
fn quoted_printable_reads_a_padded_soft_break() {
    for (body, expected, malformed) in [
        ("USD 1,200= \n.50", "USD 1,200.50", false),
        ("USD 1,200=\t \r\n.50", "USD 1,200.50", false),
        // Blanks before the `=` are text, and those after it are not.
        ("a \t= \t\r\nb=20", "a \tb ", false),
        ("a=20 \r\nb", "a \r\nb", false),
        ("a== \nb", "a=b", true),
        ("a= b\n", "a= b\n", true),
        // A lone CR ends no line.
        ("a \rb", "a \rb", false),
        ("a=\r", "a=\r", true),
    ] {
        assert_eq!(
            quoted_printable(body.as_bytes(), false),
            (expected.to_owned(), malformed),
            "{body:?}"
        );
    }
}

#[test]
fn quoted_printable_ends_the_last_line_with_the_body() {
    for (body, ended, expected, malformed) in [
        ("abc \t", false, "abc", false),
        ("abc \t", true, "abc", false),
        ("a\n  ", false, "a\n", false),
        ("abc =  ", true, "abc ", false),
        // Cut in an escape, or a URL that was never encoded.
        ("price=", false, "price=", true),
        ("price= ", false, "price=", true),
        ("price=3", true, "price=3", true),
    ] {
        assert_eq!(
            quoted_printable(body.as_bytes(), ended),
            (expected.to_owned(), malformed),
            "{body:?}"
        );
    }
}
