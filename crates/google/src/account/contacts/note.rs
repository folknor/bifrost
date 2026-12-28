//! A contact's notes, which People keeps as its biography.
//!
//! People merges a linked profile's biography into the same array. That is
//! what the person says about themselves, not a note of the user's: shown as
//! one it could not be cleared, and a form sent back after the profile changed
//! would store it in the contact. So only the contact's own is read or written.
//! <https://developers.google.com/people/api/rest/v1/people#Biography>

use serde_json::Map;

use super::source;
use crate::people::types::Biography;

const HTML: &str = "TEXT_HTML";
const PLAIN: &str = "TEXT_PLAIN";

/// The note a contact card shows, with its tags if it is an HTML one.
pub(super) fn shown(biographies: Option<&[Biography]>) -> Option<&str> {
    pick(biographies)?.value.as_deref()
}

fn pick(biographies: Option<&[Biography]>) -> Option<&Biography> {
    source::own(
        biographies,
        |biography| biography.metadata.as_ref(),
        |biography| {
            biography
                .value
                .as_deref()
                .is_some_and(|value| !value.is_empty())
        },
    )
}

/// A new note, or none when it is empty.
pub(super) fn whole(text: &str) -> Option<Biography> {
    (!text.is_empty()).then(|| Biography {
        value: Some(text.to_string()),
        content_type: Some(PLAIN.to_string()),
        metadata: None,
        extra: Map::new(),
    })
}

/// Put the new note into `biographies`, and answer whether it changes them. At
/// most one is written: the field is a singleton for a contact, and People
/// answers 400 to more.
/// <https://developers.google.com/people/api/rest/v1/people/updateContact>
pub(super) fn patch(biographies: &mut Option<Vec<Biography>>, new: Option<&str>) -> bool {
    let new = new.unwrap_or_default();
    let stored = pick(biographies.as_deref());
    let old = stored.and_then(|biography| biography.value.as_deref());
    if old.unwrap_or_default() == new {
        return false;
    }
    let mut written = whole(new);
    if let (Some(written), Some(stored)) = (&mut written, stored) {
        written.extra = stored.extra.clone();
        if stored.content_type.as_deref() == Some(HTML)
            && still_markup(old.unwrap_or_default(), new)
        {
            written.content_type = Some(HTML.to_string());
        }
    }
    *biographies = written.map(|biography| vec![biography]);
    true
}

/// Whether an edit of an HTML note left HTML. The user was shown the tags, so
/// one who corrects a word beside them expects the note to stay formatted, and
/// one who typed other text over them expects to see it as typed. A tag the
/// note did not have can be text, such as a pasted `<ada@example.test>`, which
/// HTML would hide. Best effort: a note that stays HTML reads the new words as
/// HTML too.
fn still_markup(old: &str, new: &str) -> bool {
    let old = tags(old).collect::<Vec<_>>();
    let mut new = tags(new).peekable();
    new.peek().is_some() && new.all(|tag| old.contains(&tag))
}

/// What stands between a `<` before a letter, or before `/` and a letter, and
/// the next `>`. A `>` inside an attribute ends it early.
fn tags(text: &str) -> impl Iterator<Item = &str> {
    text.split('<').skip(1).filter_map(|rest| {
        let (tag, _) = rest.split_once('>')?;
        tag.strip_prefix('/')
            .unwrap_or(tag)
            .starts_with(|first: char| first.is_ascii_alphabetic())
            .then_some(tag)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn biography(kind: &str, value: &str, primary: bool) -> Value {
        json!({"value": value, "contentType": PLAIN,
            "metadata": {"primary": primary, "source": {"type": kind, "id": kind}}})
    }

    /// The body of a patch, or `None` when nothing is written.
    fn patched(stored: &Value, new: Option<&str>) -> Option<Value> {
        let mut biographies = serde_json::from_value(stored.clone()).expect("biographies");
        patch(&mut biographies, new).then(|| serde_json::to_value(biographies).expect("json"))
    }

    fn read(stored: &Value) -> Option<String> {
        let biographies: Option<Vec<Biography>> =
            serde_json::from_value(stored.clone()).expect("biographies");
        shown(biographies.as_deref()).map(str::to_owned)
    }

    #[test]
    fn only_the_contacts_own_note_is_shown_and_written() {
        let profile = biography("PROFILE", "Director", true);
        let own = biography("CONTACT", "Met in Oslo", false);
        for stored in [json!([profile, own]), json!([own, profile])] {
            assert_eq!(read(&stored).as_deref(), Some("Met in Oslo"));
            assert_eq!(patched(&stored, Some("Met in Oslo")), None);
            assert_eq!(patched(&stored, None), Some(Value::Null));
            assert_eq!(patched(&stored, Some("")), Some(Value::Null));
            assert_eq!(
                patched(&stored, Some("Met in Rome")),
                Some(json!([{"value": "Met in Rome", "contentType": PLAIN}]))
            );
        }
        let stored = json!([profile, biography("CONTACT", "", false)]);
        assert_eq!(read(&stored), None);
        assert_eq!(patched(&stored, None), None);
        assert_eq!(patched(&stored, Some("")), None);
        assert_eq!(
            patched(&stored, Some("Mine")),
            Some(json!([{"value": "Mine", "contentType": PLAIN}]))
        );
    }

    #[test]
    fn an_html_note_stays_one_while_its_tags_do() {
        let html = |value: &str| json!([{"value": value, "contentType": HTML}]);
        let plain = |value: &str| Some(json!([{"value": value, "contentType": PLAIN}]));
        let stored = html("<p>Met <b>Ada</b></p>");
        assert_eq!(patched(&stored, Some("<p>Met <b>Ada</b></p>")), None);
        let corrected = "<p>Met <b>Eva</b></p>";
        assert_eq!(patched(&stored, Some(corrected)), Some(html(corrected)));
        for typed in [
            "Met Ada & Bob, 3 < 4 > 2",
            "<p>Met <b>Ada</b></p>\nAssistant <jane@example.test>",
        ] {
            assert_eq!(patched(&stored, Some(typed)), plain(typed));
        }
        assert_eq!(
            patched(&html("R&amp;D"), Some("R&D")),
            plain("R&D"),
            "no tag says the new text is HTML"
        );
    }
}
