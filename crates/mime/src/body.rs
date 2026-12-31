//! A message body as a list of sections, for composing and draft editing.

use bifrost_types::BodyPart;

/// One stretch of a message's content, in each form its author supplied.
///
/// Sections follow each other in the message; `text` and `html` are two
/// versions of the same section. An `html` without parts counts as none, and a
/// section without any version as not there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BodySection {
    pub text: Option<String>,
    /// Several parts when the author's HTML version is itself a sequence.
    pub html: Option<Vec<BodyPart>>,
}

impl BodySection {
    /// The body a composer writes: at most one text and one HTML document,
    /// both saying the same.
    pub fn compose(text: Option<String>, html: Option<String>) -> Vec<Self> {
        if text.is_none() && html.is_none() {
            return Vec::new();
        }
        vec![Self {
            text,
            html: html.map(|html| vec![BodyPart::Html(html)]),
        }]
    }

    /// The whole body as plain text, or `None` if a section has none.
    pub fn plain(sections: &[Self]) -> Option<String> {
        let mut whole: Option<String> = None;
        for section in sections {
            let text = match section.versions() {
                (None, None) => continue,
                (text, _) => text?,
            };
            match &mut whole {
                None => whole = Some(text.to_owned()),
                Some(whole) => {
                    if needs_line_break(whole) {
                        whole.push('\n');
                    }
                    whole.push_str(text);
                }
            }
        }
        whole
    }

    /// The whole body for an HTML reader, or `None` if no section has HTML.
    pub fn rich(sections: &[Self]) -> Option<Vec<BodyPart>> {
        let mut whole = Vec::new();
        let mut any = false;
        for section in sections {
            match section.versions() {
                (_, Some(html)) => {
                    any = true;
                    whole.extend(html.iter().cloned());
                }
                (Some(text), None) => whole.push(BodyPart::Plain(text.to_owned())),
                (None, None) => {}
            }
        }
        any.then_some(whole)
    }

    /// The text and the HTML there is something of.
    pub(crate) fn versions(&self) -> (Option<&str>, Option<&[BodyPart]>) {
        let html = self.html.as_deref().filter(|parts| !parts.is_empty());
        (self.text.as_deref(), html)
    }
}

/// Whether text appended to `before` would run into its last line. The line
/// break before a MIME delimiter is not part of the text before it.
pub(crate) fn needs_line_break(before: &str) -> bool {
    !before.is_empty() && !before.ends_with('\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_section_with_nothing_in_it_counts_as_absent() {
        let html = |text: &str| BodyPart::Html(text.into());
        let section = |text: Option<&str>, html: Option<Vec<BodyPart>>| BodySection {
            text: text.map(Into::into),
            html,
        };
        let empty = [section(None, None), section(None, Some(Vec::new()))];
        assert_eq!(BodySection::plain(&empty), None);
        assert_eq!(BodySection::rich(&empty), None);
        let body = [&empty[..], &[section(Some("message"), None)]].concat();
        assert_eq!(BodySection::plain(&body).as_deref(), Some("message"));
        let body = [
            section(Some("notice"), Some(Vec::new())),
            section(None, Some(vec![html("original")])),
        ];
        assert_eq!(
            BodySection::rich(&body),
            Some(vec![BodyPart::Plain("notice".into()), html("original")])
        );
    }
}
