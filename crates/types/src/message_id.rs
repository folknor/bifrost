//! The `References` reader every provider uses, and the rule every
//! provider's `References` writer applies to the entries of
//! `SendRequest::references` and `DraftPatch::references`.
//!
//! The two are one contract: [`parse_references`] yields each id in its
//! CFWS-free spelling (RFC 5322 `msg-id`, obsolete forms included, with
//! comments and the folding whitespace around words removed, quoted strings
//! and domain literals kept as received; a legacy id with no `@` is read as
//! its left side alone), and [`reference_entry_fault`]
//! accepts exactly that spelling, optionally in one pair of angle brackets.
//! Every id a bifrost reader hands a consumer can therefore be written back
//! as a References entry. A user replying to a message whose id has a quoted
//! local part (`<"case 42"@acme.no>`, legal to receive) expects the reply to
//! join that conversation like any other; refusing the entry would cost the
//! whole References header.
//!
//! An entry that is not one id in that spelling is refused before any write:
//! unquoted whitespace (`["a b"]` must not read back as `["a", "b"]`), a
//! comment, outer whitespace (a caller holding raw header text parses it
//! first), a lone bracket, a control character other than a tab inside a
//! quoted string, or nothing at all (blank, or only its brackets, which a
//! writer would drop and so turn a non-empty References edit into a clear).
//! An id too long for one header line beside its brackets is refused too,
//! and the reader drops it, so the reader never yields what the writer
//! refuses.
//!
//! In-Reply-To is not governed here; it is one string that may legitimately
//! hold several ids. A caller-chosen `Message-ID` has its own, stricter rule
//! ([`message_id_fault`]): an id bifrost sends as its own is never one of the
//! obsolete spellings it must accept on receipt.

use crate::{AccountError, AccountOperation, Protocol};

/// The longest id a References writer emits: `<id>` after the one space
/// that starts a folded continuation line must fit the 998-octet line limit
/// of RFC 5322 Section 2.1.1, so a writer that folds only between ids never
/// has to split one.
const MAX_REFERENCE_ID_OCTETS: usize = 998 - 3;

/// Why `entry` cannot be written as one References entry, or `None` when it
/// can.
#[must_use]
pub fn reference_entry_fault(entry: &str) -> Option<&'static str> {
    let id = reference_id(entry);
    if id.is_empty() {
        Some("a References entry holds no message id")
    } else if id.chars().any(|c| c.is_control() && c != '\t') {
        Some("a References entry contains a control character")
    } else if canonical_id(id).as_deref() != Some(id) {
        Some("a References entry is not one message id")
    } else if id.len() > MAX_REFERENCE_ID_OCTETS {
        Some("a References entry is too long to write")
    } else {
        None
    }
}

/// The message ids in a `References` header value, each in the CFWS-free
/// spelling [`reference_entry_fault`] accepts, in header order.
///
/// `raw` may still be folded: a CRLF followed by a space or tab is removed.
/// Any other line break is malformed input and invalidates the id it falls
/// in. Only `<...>` ids count; text outside them (a quoted string or a
/// comment holding a bracketed decoy, a stray word) is skipped. A bracketed
/// candidate that is not one id, or that [`reference_entry_fault`] refuses,
/// is dropped and the rest of the list still read, so one malformed entry
/// written by some other client does not cost a reply its whole thread. A
/// `<` outside quotes, comments and domain literals restarts the candidate,
/// so an unclosed bracket swallows nothing after it.
#[must_use]
pub fn parse_references(raw: &str) -> Vec<String> {
    scan_references(raw, false)
}

/// [`parse_references`] that also yields a bare `dot-atom@dot-atom` word
/// standing outside any brackets. For providers that have always handed
/// such ids through (Graph, Gmail); a header reader that requires brackets
/// uses [`parse_references`].
#[must_use]
pub fn parse_references_allowing_bare(raw: &str) -> Vec<String> {
    scan_references(raw, true)
}

/// The entries as one References value: each id in exactly one pair of angle
/// brackets, joined by one space. Callers check the entries with
/// [`validate_references`] or [`reference_entry_fault`] first; a header
/// writer folds the result only at those spaces.
#[must_use]
pub fn references_value(entries: &[String]) -> String {
    entries
        .iter()
        .map(|entry| format!("<{}>", reference_id(entry)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn scan_references(raw: &str, allow_bare: bool) -> Vec<String> {
    let text = unfold(raw);
    let chars: Vec<char> = text.chars().collect();
    let mut ids = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            c if c == ' ' || c == '\t' => i += 1,
            '(' => match skip_comment(&chars, i) {
                Some(next) => i = next,
                None => break,
            },
            '"' => match skip_quoted(&chars, i) {
                Some(next) => i = next,
                None => break,
            },
            '<' => match candidate_end(&chars, i + 1) {
                Candidate::Closed(end) => {
                    let inner: String = chars[i + 1..end].iter().collect();
                    // A line break left by `unfold` is malformed; check
                    // before CFWS removal, which could hide it in a comment.
                    if !inner.contains(['\r', '\n'])
                        && let Some(id) = canonical_id(&inner)
                        && reference_entry_fault(&id).is_none()
                    {
                        ids.push(id);
                    }
                    i = end + 1;
                }
                Candidate::Restart(at) => i = at,
                Candidate::Unclosed => break,
            },
            _ => {
                let start = i;
                while i < chars.len() && !matches!(chars[i], ' ' | '\t' | '(' | '"' | '<') {
                    i += 1;
                }
                if allow_bare {
                    let word: String = chars[start..i].iter().collect();
                    if bare_id(&word) && reference_entry_fault(&word).is_none() {
                        ids.push(word);
                    }
                }
            }
        }
    }
    ids
}

/// Remove folding: a CRLF (or a bare LF, which some stores keep) followed by
/// a space or tab. Any other CR or LF stays and fails the id it falls in.
fn unfold(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        let lf = match c {
            '\r' if chars.peek() == Some(&'\n') => {
                chars.next();
                true
            }
            '\n' => true,
            _ => false,
        };
        if lf {
            if matches!(chars.peek(), Some(' ' | '\t')) {
                continue;
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

enum Candidate {
    /// The structural `>` closing the candidate.
    Closed(usize),
    /// A structural `<` before any close: the candidate is abandoned and the
    /// scan resumes there.
    Restart(usize),
    Unclosed,
}

/// Find the end of a bracketed candidate starting at `start` (just past its
/// `<`), skipping quoted strings, comments and a domain literal that follows
/// an `@`, where a bracket is text rather than structure.
fn candidate_end(chars: &[char], start: usize) -> Candidate {
    let mut i = start;
    let mut after_at = false;
    while i < chars.len() {
        match chars[i] {
            '>' => return Candidate::Closed(i),
            '<' => return Candidate::Restart(i),
            '"' => match skip_quoted(chars, i) {
                Some(next) => {
                    i = next;
                    after_at = false;
                    continue;
                }
                None => return Candidate::Unclosed,
            },
            '(' => match skip_comment(chars, i) {
                Some(next) => {
                    i = next;
                    continue;
                }
                None => return Candidate::Unclosed,
            },
            '[' if after_at => {
                after_at = false;
                // A literal that never closes properly is not structure: scan
                // on, so the candidate ends at the next `>` and is dropped as
                // malformed rather than swallowing the ids after it.
                if let Some(next) = skip_literal(chars, i) {
                    i = next;
                    continue;
                }
            }
            '@' => after_at = true,
            ' ' | '\t' => {}
            _ => after_at = false,
        }
        i += 1;
    }
    Candidate::Unclosed
}

/// Index just past the quoted string opening at `start`, or `None` when it
/// never closes.
fn skip_quoted(chars: &[char], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Index just past the (possibly nested) comment opening at `start`.
fn skip_comment(chars: &[char], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                i += 2;
                continue;
            }
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Index just past the domain literal opening at `start`.
fn skip_literal(chars: &[char], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '[' => return None,
            ']' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// `atext` of RFC 5322 Section 3.2.3, widened to non-ASCII by RFC 6532 but
/// never to whitespace, which a reader splitting on it would cut at.
fn is_atext(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_alphanumeric() || "!#$%&'*+-/=?^_`{|}~".contains(c)
    } else {
        !c.is_whitespace() && !c.is_control()
    }
}

fn dot_atom(text: &str) -> bool {
    text.split('.')
        .all(|atom| !atom.is_empty() && atom.chars().all(is_atext))
}

/// A bare `dot-atom-text "@" dot-atom-text`.
fn bare_id(word: &str) -> bool {
    word.split_once('@')
        .is_some_and(|(left, right)| dot_atom(left) && dot_atom(right))
}

/// The CFWS-free spelling of the text between one `msg-id`'s brackets, or
/// `None` when it is not one id. Grammar: RFC 5322 Section 3.6.4 with the
/// obsolete `id-left` (a local part, so quoted strings) and `id-right` (a
/// domain, so CFWS between atoms and an obsolete domain literal) of Section
/// 4.5.4. Words are joined by dots with the CFWS around them removed; a
/// quoted string or domain literal keeps its bytes.
fn canonical_id(inner: &str) -> Option<String> {
    let chars: Vec<char> = inner.chars().collect();
    let mut i = 0;
    let mut out = String::new();
    let mut quoted_left = false;
    // id-left: word *("." word), word = atom / quoted-string.
    loop {
        i = skip_cfws(&chars, i)?;
        match chars.get(i) {
            Some('"') => {
                quoted_left = true;
                let end = skip_quoted(&chars, i)?;
                out.extend(&chars[i..end]);
                i = end;
            }
            Some(&c) if is_atext(c) => {
                while chars.get(i).is_some_and(|&c| is_atext(c)) {
                    out.push(chars[i]);
                    i += 1;
                }
            }
            _ => return None,
        }
        i = skip_cfws(&chars, i)?;
        if chars.get(i) == Some(&'.') {
            out.push('.');
            i += 1;
        } else {
            break;
        }
    }
    if i == chars.len() {
        // No `@`: not RFC 5322, but legacy mailers emit `<12345.abc>` and
        // a reply to such a message still threads by it, so a bracketed
        // dot-atom alone is one id. Only atoms: an obsolete quoted word with
        // no `@` is no id anyone emits.
        return (!quoted_left).then_some(out);
    }
    if chars.get(i) != Some(&'@') {
        return None;
    }
    out.push('@');
    i = skip_cfws(&chars, i + 1)?;
    if chars.get(i) == Some(&'[') {
        let end = skip_literal(&chars, i)?;
        out.extend(&chars[i..end]);
        i = end;
    } else {
        loop {
            i = skip_cfws(&chars, i)?;
            let start = i;
            while chars.get(i).is_some_and(|&c| is_atext(c)) {
                out.push(chars[i]);
                i += 1;
            }
            if i == start {
                return None;
            }
            i = skip_cfws(&chars, i)?;
            if chars.get(i) == Some(&'.') {
                out.push('.');
                i += 1;
            } else {
                break;
            }
        }
    }
    i = skip_cfws(&chars, i)?;
    (i == chars.len()).then_some(out)
}

/// Skip spaces, tabs and comments; `None` when a comment never closes.
fn skip_cfws(chars: &[char], mut i: usize) -> Option<usize> {
    loop {
        match chars.get(i) {
            Some(' ' | '\t') => i += 1,
            Some('(') => i = skip_comment(chars, i)?,
            _ => return Some(i),
        }
    }
}

/// RFC 5322 sections 3.4.1 and 3.6.4, with non-obsolete `dtext` and the
/// same RFC 6532 UTF-8 allowance as atoms.
fn no_fold_literal(text: &str) -> bool {
    text.strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'))
        .is_some_and(|text| {
            text.chars().all(|c| match c {
                '!'..='Z' | '^'..='~' => true,
                c => !c.is_ascii() && !c.is_whitespace() && !c.is_control(),
            })
        })
}

/// The id inside an entry: one matched `<...>` pair removed, nothing else;
/// an entry without both brackets is returned as is. Writers that carry bare
/// ids (JMAP's `references` property) use this, and header writers wrap the
/// result in exactly one pair, so every writer emits what
/// [`reference_entry_fault`] judged.
#[must_use]
pub fn reference_id(entry: &str) -> &str {
    entry
        .strip_prefix('<')
        .and_then(|inner| inner.strip_suffix('>'))
        .unwrap_or(entry)
}

/// Refuse a References list holding an entry [`reference_entry_fault`]
/// rejects, before any provider I/O. An empty list passes: it is the clear.
///
/// # Errors
///
/// `Request(InvalidArgument)` with field `references`, stamped with the
/// calling protocol and operation.
pub fn validate_references(
    entries: &[String],
    protocol: Protocol,
    operation: AccountOperation,
) -> Result<(), AccountError> {
    let reject = |fault: &'static str| {
        crate::AccountErrorBuilder::new(crate::PrimaryCause::Request(
            crate::RequestCause::InvalidArgument {
                field: Some("references"),
                message: Some(crate::DiagnosticText::user_safe(fault)),
            },
        ))
        .operation(operation)
        .protocol(protocol)
        .try_build()
        .expect("valid References rejection")
    };
    entries
        .iter()
        .find_map(|entry| reference_entry_fault(entry))
        .map_or(Ok(()), |fault| Err(reject(fault)))
}

/// Why `id` cannot be written as a caller-chosen `Message-ID`
/// (`SendRequest::message_id`), or `None` when it can. Require the
/// non-obsolete `dot-atom-text "@" (dot-atom-text / no-fold-literal)`
/// grammar, optionally wrapped in one pair of angle brackets. UTF-8 text
/// is accepted without whitespace or controls. Send journals need an id
/// that a strict server can store and return with the caller's spelling.
#[must_use]
pub fn message_id_fault(id: &str) -> Option<&'static str> {
    let valid = reference_id(id)
        .split_once('@')
        .is_some_and(|(left, right)| dot_atom(left) && (dot_atom(right) || no_fold_literal(right)));
    (!valid)
        .then_some("a Message-ID must have a dot-atom before @ and a dot-atom or literal after it")
}

/// Validate a caller-chosen `Message-ID` and return it without its angle
/// brackets, ready for a header writer to wrap in one pair or for JMAP's
/// bare `messageId`. `None` passes through: the send path mints one.
///
/// # Errors
///
/// `Request(InvalidArgument)` with field `message_id`, stamped with the
/// calling protocol and operation, when [`message_id_fault`] refuses it.
pub fn validate_message_id(
    id: Option<&str>,
    protocol: Protocol,
    operation: AccountOperation,
) -> Result<Option<&str>, AccountError> {
    let reject = |fault: &'static str| {
        crate::AccountErrorBuilder::new(crate::PrimaryCause::Request(
            crate::RequestCause::InvalidArgument {
                field: Some("message_id"),
                message: Some(crate::DiagnosticText::user_safe(fault)),
            },
        ))
        .operation(operation)
        .protocol(protocol)
        .try_build()
        .expect("valid Message-ID rejection")
    };
    let Some(id) = id else { return Ok(None) };
    message_id_fault(id).map_or(Ok(Some(reference_id(id))), |fault| Err(reject(fault)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_caller_message_id_is_one_left_at_right_id() {
        for ok in [
            "<a@b>",
            "a@b",
            "<a.1@b.example>",
            "<\u{e9}@b>",
            "a@[1.2.3.4]",
            "<a@[IPv6:2001:db8::1]>",
            "a@[]",
            "a@[x@>\"(y]",
            "a@[\u{e9}]",
        ] {
            assert_eq!(message_id_fault(ok), None, "{ok:?}");
        }
        for bad in [
            "a..b@c",
            ".a@c",
            "a.@c",
            "a:b@c",
            "a@.b",
            "a@b.",
            "a@b..c",
            "a@b:c",
            "",
            "<>",
            "a",
            "<a>",
            "@b",
            "a@",
            "<a@>",
            "a@b@c",
            "<a b@c>",
            "<a@b",
            "a@[x y]",
            "a@[x\\y]",
            "a@[x[y]",
            "a@[x",
            "a@[x]y",
            "a@[x\u{1}]",
            "\"a\"@b",
            "a(comment)@b",
            " a@b",
            "<<a@b>>",
        ] {
            assert!(message_id_fault(bad).is_some(), "{bad:?}");
        }
        let op = AccountOperation::Send;
        assert_eq!(
            validate_message_id(Some("<a@b>"), Protocol::Imap, op).unwrap(),
            Some("a@b")
        );
        assert_eq!(validate_message_id(None, Protocol::Imap, op).unwrap(), None);
        let err = validate_message_id(Some("a..b@c"), Protocol::Jmap, op).unwrap_err();
        assert!(matches!(
            err.chain().outermost(),
            crate::Cause::Request(crate::RequestCause::InvalidArgument {
                field: Some("message_id"),
                ..
            })
        ));
    }

    #[test]
    fn an_entry_is_one_whole_message_id() {
        for ok in [
            "<a@b>",
            "a@b",
            "<\u{e9}@b>",
            "<a@[1.2.3.4]>",
            "<\"case 42\"@acme.no>",
            "\"a\\\"(b)<c>\"@d",
            "\"a\tb\"@c",
            "<a@[x> y]>",
            "a.\"b c\".d@e.f",
            "<12345.legacy>",
        ] {
            assert_eq!(reference_entry_fault(ok), None, "{ok:?}");
        }
        let long = format!("{}@b", "a".repeat(MAX_REFERENCE_ID_OCTETS - 2));
        assert_eq!(reference_entry_fault(&long), None);
        assert!(reference_entry_fault(&format!("a{long}")).is_some());
        for bad in [
            "<a @ b>",
            "<a(x)@b>",
            "\"a\"@b c",
            "\"unclosed@b",
            "\"a\r\nb\"@c",
            "\"a\u{1}\"@c",
            "a@b.",
            "a@[x[y]",
            "a\u{a0}b@c",
            "<a b@c>",
            "<a@b> ",
            " <a@b>",
            "<a@b>\r\n<c@d>",
            "a\u{a0}b",
            "",
            "<>",
            "<a\u{1}@b>",
            "<a@b",
            "a@b>",
            "<<a@b>>",
            "a@b><c@d",
        ] {
            assert!(reference_entry_fault(bad).is_some(), "{bad:?}");
        }
    }

    #[test]
    fn the_reader_yields_cfws_free_ids_and_skips_what_is_not_one() {
        let raw = "\"<decoy@q>\" (c <decoy@c>) <a (x)@ b . c> <\"case\r\n 42\"@acme.no> \
                   <> <x y@z> <broken <parent@x> <d@[1> 2]> bare@word <tail";
        assert_eq!(
            parse_references(raw),
            ["a@b.c", "\"case 42\"@acme.no", "parent@x", "d@[1> 2]"]
        );
        assert_eq!(
            parse_references_allowing_bare(raw),
            [
                "a@b.c",
                "\"case 42\"@acme.no",
                "parent@x",
                "d@[1> 2]",
                "bare@word"
            ]
        );
        // A line break that is not a fold invents nothing.
        assert!(parse_references("<pa\r\nrent@x>").is_empty());
        assert_eq!(
            parse_references("<a(note\r\nbroken)@b> <parent@x>"),
            ["parent@x"]
        );
        // A malformed literal costs only its own candidate.
        assert_eq!(
            parse_references("<bad@[x[y]> <a@[x> <parent@x>"),
            ["parent@x"]
        );
        // A legacy id with no `@` is a bracketed dot-atom, never a quoted word.
        assert_eq!(parse_references("<12345.legacy> <\"q\">"), ["12345.legacy"]);
        // An id too long to write back is not handed out.
        let long = format!("<{}@b>", "a".repeat(MAX_REFERENCE_ID_OCTETS));
        assert!(parse_references(&long).is_empty());
    }

    #[test]
    fn every_id_the_reader_yields_round_trips_through_the_writer() {
        let entries: Vec<String> = [
            "first@x",
            "\"case 42\"@acme.no",
            "\"t\tab\\\" (q)\"@x",
            "d@[1> 2]",
            "last@x",
        ]
        .map(String::from)
        .to_vec();
        assert!(validate_references(&entries, Protocol::Imap, AccountOperation::Send).is_ok());
        let value = references_value(&entries);
        assert_eq!(parse_references(&value), entries);
        assert_eq!(parse_references_allowing_bare(&value), entries);
        for id in parse_references(&value) {
            assert_eq!(reference_entry_fault(&id), None, "{id:?}");
        }
    }

    #[test]
    fn reference_id_strips_one_bracket_pair_only() {
        assert_eq!(reference_id("<a@b>"), "a@b");
        assert_eq!(reference_id("<<a@b>>"), "<a@b>");
        assert_eq!(reference_id("a@b"), "a@b");
        assert_eq!(reference_id("<a@b"), "<a@b");
    }

    #[test]
    fn validation_names_the_field_and_passes_the_clear() {
        assert!(validate_references(&[], Protocol::Graph, AccountOperation::DraftUpdate).is_ok());
        let err = validate_references(
            &["<a@b>".into(), "<c d@e>".into()],
            Protocol::Graph,
            AccountOperation::DraftUpdate,
        )
        .unwrap_err();
        assert_eq!(err.operation(), Some(AccountOperation::DraftUpdate));
    }
}
