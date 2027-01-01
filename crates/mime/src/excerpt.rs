//! The start of a message as text, for a list of messages.
//!
//! Reading the HTML is no rendering. It gives the words in reading order,
//! without markup, styles and scripts. Hidden text stays: senders put a summary there for this
//! very purpose. The names of images are left out, since most mail with images
//! starts with a logo or a spacer.

use html5gum::emitters::default::DefaultEmitter;
use html5gum::{Token, Tokenizer};

use bifrost_types::BodyPart;

use super::body::needs_line_break;

/// The start of `parts` as text, one below the other, at most `limit` bytes and
/// never half a character. Takes no more of `parts` than it needs.
///
/// This is for a list of messages. See [`crate::select_excerpt`] for a message
/// that this crate has parsed.
pub fn excerpt(parts: impl IntoIterator<Item = BodyPart>, limit: usize) -> String {
    let mut excerpt = String::new();
    for part in parts {
        let text = match part {
            BodyPart::Plain(text) => text,
            BodyPart::Html(html) => html_text(&html, limit),
            _ => continue,
        };
        // Once something does not fit, nothing behind it may follow: that would
        // read as if nothing were between them.
        let line_break = usize::from(needs_line_break(&excerpt));
        let Some(room) = limit.checked_sub(excerpt.len() + line_break) else {
            break;
        };
        let kept = &text[..text.floor_char_boundary(room)];
        if !kept.is_empty() {
            excerpt.push_str(&"\n"[..line_break]);
            excerpt.push_str(kept);
        }
        if kept.len() < text.len() {
            break;
        }
    }
    excerpt
}

/// The text of `document`, which can end soon after `enough` bytes.
fn html_text(document: &str, enough: usize) -> String {
    let mut emitter = DefaultEmitter::default();
    // Without this the content of a style or script reads as tags.
    emitter.naively_switch_states(true);
    let mut text = Text::default();
    let mut templates = 0_usize;
    let mut raw = false;
    for token in Tokenizer::new_with_emitter(document, emitter) {
        if text.out.len() >= enough {
            break;
        }
        let Ok(token) = token;
        match token {
            Token::StartTag(tag) => {
                if tag.name.as_slice() == b"template" {
                    templates += 1;
                }
                raw = is_raw_text(&tag.name);
                text.separate(&tag.name);
            }
            Token::EndTag(tag) => {
                if tag.name.as_slice() == b"template" {
                    templates = templates.saturating_sub(1);
                }
                raw = false;
                text.separate(&tag.name);
            }
            Token::String(string) if !raw && templates == 0 => {
                for ch in String::from_utf8_lossy(&string).chars() {
                    text.push(ch);
                }
            }
            _ => {}
        }
    }
    text.out
}

/// Elements whose content is no text of the document. No tag starts inside one,
/// so the next end tag is its own.
fn is_raw_text(name: &[u8]) -> bool {
    matches!(
        name,
        b"style" | b"script" | b"title" | b"iframe" | b"noembed" | b"noscript"
    )
}

#[derive(Default)]
struct Text {
    out: String,
    /// What separates the next word from the one before it.
    gap: Option<char>,
    /// Characters without a width since the last visible one.
    invisible: String,
}

impl Text {
    fn push(&mut self, ch: char) {
        if ch.is_whitespace() {
            self.gap = self.gap.or(Some(' '));
            self.invisible.clear();
        } else if is_invisible(ch) {
            // Senders pad a hidden summary with long runs of these. A single one
            // inside a word matters, in Persian or in a compound emoji.
            if self.gap.is_none() && !self.out.is_empty() {
                self.invisible.push(ch);
            }
        } else {
            if let Some(gap) = self.gap.take()
                && !self.out.is_empty()
            {
                self.out.push(gap);
            }
            let between = std::mem::take(&mut self.invisible);
            if between.chars().count() == 1 {
                self.out.push_str(&between);
            }
            self.out.push(ch);
        }
    }

    /// A tag such as `span` does not end a word.
    fn separate(&mut self, tag: &[u8]) {
        let gap = match tag {
            b"td" | b"th" | b"option" | b"button" | b"textarea" => self.gap.unwrap_or(' '),
            b"address" | b"article" | b"aside" | b"blockquote" | b"body" | b"br" | b"caption"
            | b"center" | b"dd" | b"details" | b"dir" | b"div" | b"dl" | b"dt" | b"fieldset"
            | b"figcaption" | b"figure" | b"footer" | b"form" | b"h1" | b"h2" | b"h3" | b"h4"
            | b"h5" | b"h6" | b"head" | b"header" | b"hr" | b"html" | b"legend" | b"li"
            | b"main" | b"menu" | b"nav" | b"ol" | b"p" | b"pre" | b"section" | b"summary"
            | b"table" | b"tbody" | b"tfoot" | b"thead" | b"tr" | b"ul" => '\n',
            _ => return,
        };
        self.gap = Some(gap);
        self.invisible.clear();
    }
}

fn is_invisible(ch: char) -> bool {
    matches!(
        ch,
        '\u{ad}' | '\u{34f}' | '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}'
    )
}

#[cfg(test)]
#[path = "excerpt_tests.rs"]
mod tests;
