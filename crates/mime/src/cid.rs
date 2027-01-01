//! Which Content-IDs an HTML document shows (RFC 2392).
//!
//! A client can hide a part that the HTML shows from its list of attachments.
//! A reference counted by mistake therefore hides a file the user never gets to
//! see, while a missed one only lists a picture that is also in the text. So
//! only the places where HTML loads something to show count. A `cid:` in the
//! text, in a comment or in a link does not.

use std::collections::{BTreeMap, HashSet};
use std::iter::Peekable;
use std::str::Chars;

use bifrost_types::BodyPart;
use html5gum::emitters::default::DefaultEmitter;
use html5gum::{HtmlString, Spanned, StartTag, Token, Tokenizer};
use percent_encoding::percent_decode_str;

/// The ones of `known` that the HTML shows.
pub(crate) fn shown<'a>(html: &[BodyPart], known: &HashSet<&'a str>) -> HashSet<&'a str> {
    let mut found = HashSet::new();
    for part in html {
        if let BodyPart::Html(document) = part {
            each_url(document, &mut |url| found.extend(resolve(url, known)));
        }
    }
    found
}

/// One reference shows one part. A sender that leaves the percent-encoding out,
/// or puts the encoded id in the Content-ID header too, means the literal
/// spelling. If another part has the decoded id, the reference is to that one.
fn resolve<'a>(url: &str, known: &HashSet<&'a str>) -> Option<&'a str> {
    // The URL standard removes line breaks and tabs anywhere in a URL.
    let url = url.replace(['\t', '\n', '\r'], "");
    let url = url.trim_matches(|ch: char| ch <= ' ');
    let (scheme, id) = url.split_at_checked(4)?;
    if !scheme.eq_ignore_ascii_case("cid:") {
        return None;
    }
    let id = id.split('#').next().unwrap_or_default();
    percent_decode_str(id)
        .decode_utf8()
        .ok()
        .and_then(|decoded| known.get(decoded.as_ref()))
        .or_else(|| known.get(id))
        .copied()
}

/// Calls `found` with each URL of something the document shows.
fn each_url(document: &str, found: &mut dyn FnMut(&str)) {
    let mut emitter = DefaultEmitter::default();
    // Without this the content of a style or textarea reads as tags.
    emitter.naively_switch_states(true);
    let mut templates = 0_usize;
    let mut style = false;
    for token in Tokenizer::new_with_emitter(document, emitter) {
        let Ok(token) = token;
        match token {
            Token::StartTag(tag) => {
                if tag.name == b"template" {
                    templates += 1;
                }
                style = tag.name == b"style";
                if templates == 0 {
                    tag_urls(&tag, found);
                }
            }
            Token::EndTag(tag) => {
                if tag.name == b"template" {
                    templates = templates.saturating_sub(1);
                }
                style = false;
            }
            Token::String(text) if style && templates == 0 => {
                css_urls(&String::from_utf8_lossy(&text), found);
            }
            _ => {}
        }
    }
}

fn tag_urls(tag: &StartTag<()>, found: &mut dyn FnMut(&str)) {
    let attributes = Attributes(&tag.attributes);
    if let Some(css) = attributes.get("style") {
        css_urls(&css, found);
    }
    let names: &[&str] = match tag.name.as_slice() {
        b"img" | b"iframe" | b"frame" | b"embed" | b"audio" | b"source"
        // Outlook writes VML for its own pictures and backgrounds.
        | b"v:imagedata" | b"v:fill" => &["src"],
        // An old spelling of img. The SVG image is below.
        b"image" => &["src"],
        b"input" if attributes.is_image_button() => &["src"],
        b"video" => &["src", "poster"],
        b"object" => &["data"],
        b"body" | b"table" | b"thead" | b"tbody" | b"tfoot" | b"tr" | b"td" | b"th" => {
            &["background"]
        }
        b"link" if attributes.is_stylesheet() => &["href"],
        _ => &[],
    };
    for name in names {
        if let Some(url) = attributes.get(name) {
            found(&url);
        }
    }
    // SVG reads the old spelling only without the new one, even an empty one.
    if matches!(tag.name.as_slice(), b"image" | b"use" | b"feimage")
        && let Some(url) = attributes
            .get("href")
            .or_else(|| attributes.get("xlink:href"))
    {
        found(&url);
    }
    if matches!(tag.name.as_slice(), b"img" | b"source")
        && let Some(candidates) = attributes.get("srcset")
    {
        srcset_urls(&candidates, found);
    }
}

struct Attributes<'a>(&'a BTreeMap<HtmlString, Spanned<HtmlString, ()>>);

impl Attributes<'_> {
    fn get(&self, name: &str) -> Option<String> {
        self.0
            .get(name.as_bytes())
            .map(|value| String::from_utf8_lossy(value).into_owned())
    }

    fn is_image_button(&self) -> bool {
        self.get("type")
            .is_some_and(|ty| ty.eq_ignore_ascii_case("image"))
    }

    fn is_stylesheet(&self) -> bool {
        self.get("rel").is_some_and(|rel| {
            rel.split_ascii_whitespace()
                .any(|word| word.eq_ignore_ascii_case("stylesheet"))
        })
    }
}

/// The candidates are versions of one picture, and which one shows depends on
/// the screen. So all of them count, except one with a descriptor that makes
/// every browser skip it.
fn srcset_urls(value: &str, found: &mut dyn FnMut(&str)) {
    let separator = |ch: char| ch.is_ascii_whitespace() || ch == ',';
    let mut rest = value.trim_start_matches(separator);
    while !rest.is_empty() {
        let end = rest
            .find(|ch: char| ch.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let (word, tail) = rest.split_at(end);
        // A comma inside the word is part of the URL.
        let url = word.trim_end_matches(',');
        if url.len() < word.len() {
            found(url);
            rest = tail;
        } else {
            let (descriptors, next) = split_descriptors(tail);
            if is_descriptor(descriptors) {
                found(url);
            }
            rest = next;
        }
        rest = rest.trim_start_matches(separator);
    }
}

/// A comma inside parentheses does not end the descriptors.
fn split_descriptors(value: &str) -> (&str, &str) {
    let mut inside = false;
    for (index, ch) in value.char_indices() {
        match ch {
            '(' => inside = true,
            ')' => inside = false,
            ',' if !inside => return (&value[..index], &value[index + 1..]),
            _ => {}
        }
    }
    (value, "")
}

fn is_descriptor(value: &str) -> bool {
    let mut words = value.split_ascii_whitespace();
    let whole = |word: &str, unit: char| {
        word.strip_suffix(unit).is_some_and(|number| {
            number.bytes().all(|byte| byte.is_ascii_digit())
                && number.bytes().any(|byte| byte != b'0')
        })
    };
    // Rust also reads "inf", "NaN", "1." and a leading plus as numbers.
    let density = |word: &str| {
        word.strip_suffix('x').is_some_and(|number| {
            let point = number.split_once('.');
            !number.starts_with('+')
                && point.is_none_or(|(_, rest)| rest.starts_with(|ch: char| ch.is_ascii_digit()))
                && !number.contains(|ch: char| ch.is_ascii_alphabetic() && ch != 'e' && ch != 'E')
                && number.parse::<f64>().is_ok_and(|number| number >= 0.0)
        })
    };
    match (words.next(), words.next(), words.next()) {
        (None, _, _) => true,
        (Some(one), None, _) => whole(one, 'w') || density(one),
        (Some(one), Some(two), None) => {
            (whole(one, 'w') && whole(two, 'h')) || (whole(one, 'h') && whole(two, 'w'))
        }
        _ => false,
    }
}

/// The `url()` values of a stylesheet or a `style` attribute. This follows the
/// tokens of CSS Syntax Level 3 section 4 as far as it takes to tell a URL from
/// the same characters in a comment, a string or another function's name.
fn css_urls(css: &str, found: &mut dyn FnMut(&str)) {
    let mut chars = css.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '/' if chars.next_if_eq(&'*').is_some() => skip_comment(&mut chars),
            '"' | '\'' => {
                css_string(&mut chars, ch);
            }
            _ if in_name(ch) || matches!(ch, '#' | '@') => {
                let name = css_name(&mut chars, ch);
                if chars.next_if_eq(&'(').is_some()
                    && name.eq_ignore_ascii_case("url")
                    && let Some(url) = css_url(&mut chars)
                {
                    found(&url);
                }
            }
            _ => {}
        }
    }
}

type Css<'a> = Peekable<Chars<'a>>;

fn in_name(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '\\') || !ch.is_ascii()
}

fn skip_comment(chars: &mut Css<'_>) {
    while let Some(ch) = chars.next() {
        if ch == '*' && chars.next_if_eq(&'/').is_some() {
            return;
        }
    }
}

fn css_name(chars: &mut Css<'_>, first: char) -> String {
    let mut name = String::new();
    let mut next = Some(first);
    while let Some(ch) = next {
        if ch == '\\' {
            name.extend(css_escape(chars));
        } else {
            name.push(ch);
        }
        next = chars.next_if(|ch| in_name(*ch));
    }
    name
}

/// The character behind a backslash. None for an escaped line break.
fn css_escape(chars: &mut Css<'_>) -> Option<char> {
    let mut code = 0;
    let mut digits = 0;
    while digits < 6
        && let Some(digit) = chars.peek().and_then(|ch| ch.to_digit(16))
    {
        chars.next();
        code = code * 16 + digit;
        digits += 1;
    }
    if digits == 0 {
        return chars.next().filter(|ch| !is_line_break(*ch));
    }
    if chars.next_if_eq(&'\r').is_some() {
        chars.next_if_eq(&'\n');
    } else {
        chars.next_if(char::is_ascii_whitespace);
    }
    Some(
        char::from_u32(code)
            .filter(|ch| *ch != '\0')
            .unwrap_or(char::REPLACEMENT_CHARACTER),
    )
}

fn is_line_break(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\x0c')
}

/// None if a line break ends the string, which makes it invalid.
fn css_string(chars: &mut Css<'_>, quote: char) -> Option<String> {
    let mut value = String::new();
    while let Some(ch) = chars.next_if(|ch| !is_line_break(*ch)) {
        if ch == quote {
            return Some(value);
        }
        if ch == '\\' {
            value.extend(css_escape(chars));
        } else {
            value.push(ch);
        }
    }
    chars.peek().is_none().then_some(value)
}

/// The argument of `url(`. None if the browser drops it as a bad URL.
fn css_url(chars: &mut Css<'_>) -> Option<String> {
    while chars.next_if(char::is_ascii_whitespace).is_some() {}
    if let Some(quote) = chars.next_if(|ch| matches!(ch, '"' | '\'')) {
        return css_string(chars, quote);
    }
    let mut value = String::new();
    let mut ended = false;
    let mut bad = false;
    while let Some(ch) = chars.next() {
        match ch {
            ')' => return (!bad).then_some(value),
            '\\' => {
                bad |= ended || chars.peek().is_some_and(|ch| is_line_break(*ch));
                value.extend(css_escape(chars));
            }
            _ if ch.is_ascii_whitespace() => ended = true,
            '"' | '\'' | '(' => bad = true,
            _ => {
                bad |= ended;
                value.push(ch);
            }
        }
    }
    (!bad).then_some(value)
}

#[cfg(test)]
#[path = "cid_tests.rs"]
mod tests;
