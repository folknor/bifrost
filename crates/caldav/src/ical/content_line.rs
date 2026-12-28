//! One logical (unfolded) iCalendar line taken apart: its name, parameters and
//! value.
//!
//! caldata's `LineReader` unfolds the body; this module owns the grammar
//! inside a line. The projection, the zone reader and the attendee writer all
//! split a header here, so none of them can place a parameter boundary where
//! another does not. caldata's own content-line parser takes a parameter name
//! as everything up to the next `=` anywhere on the line, so a parameter
//! without a value fails the line, or reads part of the value as a name
//! (`LOCATION;X:https://h/?a=b:c`).
//!
//! Two shapes outside RFC 5545 are read rather than refused, because an
//! Outlook user expects the meeting to show whatever a vendor put on one line:
//!
//! - A parameter with no value (`;X-FOO`) is that parameter with an empty
//!   value, exactly as `;X-FOO=` is. It stays in [`Params`], so a writer that
//!   would delete it still sees it. An empty segment (`;;`) names nothing.
//! - Exchange's text-escaped CN (see [`legacy_cn_end`]).
//!
//! No line is skipped. A header whose boundaries cannot be established (an
//! unclosed quote, no value) is an error: how much of it is damaged is
//! unknown, and the property it belongs to may be the event's start.

use bifrost_dav_core::content_line::{unescape_param, unescape_text};

#[derive(Debug)]
pub(super) struct ContentLine {
    /// Upper case.
    pub(super) name: String,
    pub(super) params: Params,
    /// As written, with no TEXT unescaping.
    pub(super) value: String,
}

/// Every parameter of a line in order: its name in upper case and its decoded
/// values. A name can repeat and a value can be empty.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Params(pub(super) Vec<(String, Vec<String>)>);

impl Params {
    /// Every value given for `name`, over repeats and list members alike.
    pub(super) fn values<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |(param, _)| param == name)
            .flat_map(|(_, values)| values)
            .map(String::as_str)
    }

    /// The first value given for `name`. An empty one states nothing and is
    /// passed over: `DTSTART;TZID;TZID=Europe/Oslo:` is on Oslo time.
    pub(super) fn get(&self, name: &str) -> Option<&str> {
        self.values(name).find(|value| !value.is_empty())
    }
}

/// A line split at its boundaries.
#[derive(Debug)]
pub(super) struct Header<'a> {
    /// As spelled.
    pub(super) name: &'a str,
    pub(super) params: Vec<Segment<'a>>,
    pub(super) value: &'a str,
}

/// One `;`-introduced parameter.
#[derive(Debug)]
pub(super) struct Segment<'a> {
    /// The parameter as written, without its `;`.
    pub(super) raw: &'a str,
    /// The name as written, empty for an empty segment.
    pub(super) key: &'a str,
    /// The decoded values; a parameter without a value has one empty one.
    pub(super) values: Vec<String>,
}

pub(super) fn parse(line: &str) -> Result<ContentLine, &'static str> {
    let header = split(line)?;
    Ok(ContentLine {
        name: header.name.to_uppercase(),
        params: Params(
            header
                .params
                .into_iter()
                .filter(|segment| !segment.key.is_empty())
                .map(|segment| (segment.key.to_uppercase(), segment.values))
                .collect(),
        ),
        value: header.value.to_owned(),
    })
}

pub(super) fn split(line: &str) -> Result<Header<'_>, &'static str> {
    let end = line
        .find([';', ':'])
        .ok_or("a property has no \":\" before its value")?;
    let (name, mut rest) = line.split_at(end);
    if name.is_empty() {
        return Err("a property has no name");
    }
    let mut params = Vec::new();
    while let Some(text) = rest.strip_prefix(';') {
        let key_end = text
            .find(['=', ';', ':'])
            .ok_or("a property has no \":\" before its value")?;
        let key = &text[..key_end];
        let (values, end) = if text[key_end..].starts_with('=') {
            if key.is_empty() {
                return Err("a parameter has no name");
            }
            let (values, length) = values(key, &text[key_end + 1..])?;
            (values, key_end + 1 + length)
        } else if key.contains('"') {
            // A quote opens a value, never a name: the boundaries found
            // after it cannot be trusted.
            return Err("a parameter name holds a quote");
        } else {
            (vec![String::new()], key_end)
        };
        params.push(Segment {
            raw: &text[..end],
            key,
            values,
        });
        rest = &text[end..];
    }
    let value = rest
        .strip_prefix(':')
        .ok_or("text follows a quoted parameter value")?;
    Ok(Header {
        name,
        params,
        value,
    })
}

/// The decoded values at the head of `text`, and how far they reach.
fn values(key: &str, text: &str) -> Result<(Vec<String>, usize), &'static str> {
    if key.eq_ignore_ascii_case("CN")
        && let Some(end) = legacy_cn_end(text)
    {
        return Ok((vec![unescape_text(&text[..end])], end));
    }
    let mut values = Vec::with_capacity(1);
    let mut at = 0;
    loop {
        let rest = &text[at..];
        if let Some(quoted) = rest.strip_prefix('"') {
            let close = quoted
                .find('"')
                .ok_or("a quoted parameter value is not closed")?;
            values.push(unescape_param(&quoted[..close]));
            at += close + 2;
        } else {
            let end = rest
                .find([';', ':', ','])
                .ok_or("a property has no \":\" before its value")?;
            values.push(unescape_param(&rest[..end]));
            at += end;
        }
        if !text[at..].starts_with(',') {
            return Ok((values, at));
        }
        at += 1;
    }
}

/// Where an Exchange text-escaped CN ends, `None` when this is not one.
///
/// Exchange sometimes emits `CN=Doe\, John` unquoted, where RFC 5545 wants a
/// quoted value and the grammar would cut the name at the comma. Only an
/// unquoted value holding an escaped `\,` or `\;` is read so. Confining the
/// tolerance to that shape keeps every other CN a pure RFC 6868 decode, in
/// which a backslash is a literal character: a blanket TEXT unescape would eat
/// it. A `:` ends the value whatever precedes it, since TEXT has no escape for
/// one, and a quoted list member means the value is an ordinary list.
fn legacy_cn_end(text: &str) -> Option<usize> {
    let mut escaped = false;
    let mut found = false;
    let mut member_start = true;
    for (index, ch) in text.char_indices() {
        match ch {
            ':' => return found.then_some(index),
            ';' if !escaped => return found.then_some(index),
            '"' if member_start => return None,
            ',' | ';' if escaped => found = true,
            _ => {}
        }
        member_start = ch == ',' && !escaped;
        escaped = ch == '\\' && !escaped;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(line: &str) -> Vec<(String, Vec<String>)> {
        parse(line).expect("a readable line").params.0
    }

    fn owned(name: &str, values: &[&str]) -> (String, Vec<String>) {
        (
            name.to_owned(),
            values.iter().map(|value| (*value).to_owned()).collect(),
        )
    }

    #[test]
    fn parameters_keep_their_order_repeats_and_members() {
        assert_eq!(params("EXDATE:x"), Vec::new());
        assert_eq!(
            params("EXDATE;TZID=\"a,b\";x-y=c,,d;TZID=e^n:x"),
            [
                owned("TZID", &["a,b"]),
                owned("X-Y", &["c", "", "d"]),
                owned("TZID", &["e\n"]),
            ]
        );
        assert_eq!(
            params("EXDATE;TZID=\"a\",\"b\":x"),
            [owned("TZID", &["a", "b"])]
        );
    }

    #[test]
    fn a_parameter_without_a_value_reads_as_an_empty_one() {
        assert_eq!(
            params("X-FOO;BAR;TYPE=1:x"),
            [owned("BAR", &[""]), owned("TYPE", &["1"])]
        );
        assert_eq!(params("X-FOO;BAR:x"), [owned("BAR", &[""])]);
        assert_eq!(params("X-FOO;;TYPE=1;:x"), [owned("TYPE", &["1"])]);
        // The value can hold every delimiter of the header.
        let line = parse("LOCATION;FOO:https://h/?x=a:b;c").expect("readable");
        assert_eq!(line.value, "https://h/?x=a:b;c");
        assert_eq!(line.params.0, [owned("FOO", &[""])]);
    }

    #[test]
    fn an_empty_value_yields_to_a_stated_one() {
        for line in [
            "DTSTART;TZID;TZID=Europe/Oslo:x",
            "DTSTART;TZID=;TZID=Europe/Oslo:x",
            "DTSTART;TZID=,Europe/Oslo:x",
        ] {
            let line = parse(line).expect("readable");
            assert_eq!(line.params.get("TZID"), Some("Europe/Oslo"));
        }
        assert_eq!(parse("DTSTART;TZID:x").unwrap().params.get("TZID"), None);
    }

    #[test]
    fn a_header_without_certain_boundaries_is_refused() {
        for line in [
            "SUMMARY",
            ":x",
            "SUMMARY;FOO",
            "SUMMARY;FOO=bar",
            "SUMMARY;=bar:x",
            "SUMMARY;FOO=\"bar:x",
            "SUMMARY;FOO=\"bar\"baz:x",
            "LOCATION;FO\"O:https://h/?x=a:b",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn only_an_escaped_separator_makes_a_cn_legacy() {
        let cn = |line: &str| {
            let line = parse(line).expect("readable");
            (line.params.0, line.value)
        };
        for (line, names) in [
            ("ATTENDEE;CN=Doe\\, John:mailto:j@x", vec!["Doe, John"]),
            ("ATTENDEE;CN=Doe\\; John:mailto:j@x", vec!["Doe; John"]),
            // The colon ends the value even after a backslash.
            ("ATTENDEE;CN=Doe\\, John\\:mailto:j@x", vec!["Doe, John\\"]),
            ("ATTENDEE;CN=John\\:mailto:j@x", vec!["John\\"]),
            // An escaped backslash does not escape the comma after it.
            ("ATTENDEE;CN=A\\\\,B:mailto:j@x", vec!["A\\\\", "B"]),
            (
                "ATTENDEE;CN=Alice,\"Doe\\, John:VP\":mailto:j@x",
                vec!["Alice", "Doe\\, John:VP"],
            ),
        ] {
            assert_eq!(
                cn(line),
                (vec![owned("CN", &names)], "mailto:j@x".to_owned()),
                "{line}"
            );
        }
    }
}
