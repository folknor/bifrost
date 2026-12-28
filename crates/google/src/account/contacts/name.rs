//! Which of a person's names is the contact's, and what a new display name
//! does to its parts.
//!
//! People composes `displayName` from the parts and takes no write of it, so a
//! rename is an edit of the parts. `bifrost_types::contact::name` decides which
//! ones; a name that is none of them goes undivided into `givenName`, where
//! People puts a name without a family name.
//! <https://developers.google.com/people/api/rest/v1/people#Name>

use bifrost_types::contact::name::{NameEdit, NamePart, NamePartKind, edit};
use serde_json::{Map, Value};

use crate::people::types::Name;

/// The slots of a People name, each with the member that spells its sound.
const SLOTS: [(&str, &str, NamePartKind); 5] = [
    (
        "honorificPrefix",
        "phoneticHonorificPrefix",
        NamePartKind::Prefix,
    ),
    ("givenName", "phoneticGivenName", NamePartKind::Given),
    ("middleName", "phoneticMiddleName", NamePartKind::Middle),
    ("familyName", "phoneticFamilyName", NamePartKind::Family),
    (
        "honorificSuffix",
        "phoneticHonorificSuffix",
        NamePartKind::Suffix,
    ),
];

/// What a `display_name` patch does to the person's names.
#[derive(Debug)]
pub(super) enum NamePatch {
    Unchanged,
    Clear,
    Set(Box<Name>),
}

/// The name a contact card shows. People merges the names of every source into
/// one array and promises no order, so the first is not always the same one.
/// An Outlook user who saved a colleague under a name of their own keeps seeing
/// that name, so the contact's own comes before the profile's.
pub(super) fn shown(names: Option<&[Name]>) -> Option<&str> {
    pick(names)?.display_name.as_deref()
}

/// The name of a person in the directory, where no source is the user's own.
pub(super) fn shown_in_directory(names: Option<&[Name]>) -> Option<&str> {
    primary(names)?.display_name.as_deref()
}

fn pick(names: Option<&[Name]>) -> Option<&Name> {
    names
        .unwrap_or_default()
        .iter()
        .filter(|name| is_own(name) && has_display(name))
        // The source id settles two CONTACT sources the same way on every
        // read, so the name edited is the one the user was shown.
        .min_by_key(|name| {
            let name = *name;
            (
                source(name, "type").is_none(),
                !is_primary(name),
                source(name, "id").unwrap_or_default(),
            )
        })
        .or_else(|| primary(names))
}

fn primary(names: Option<&[Name]>) -> Option<&Name> {
    let mut names = names
        .unwrap_or_default()
        .iter()
        .filter(|name| has_display(name));
    let first = names.next()?;
    if is_primary(first) {
        return Some(first);
    }
    names.find(|name| is_primary(name)).or(Some(first))
}

fn has_display(name: &Name) -> bool {
    name.display_name
        .as_deref()
        .is_some_and(|name| !name.trim().is_empty())
}

/// Whether the name is the saved contact's rather than a profile's.
fn is_own(name: &Name) -> bool {
    source(name, "type").is_none_or(|kind| kind == "CONTACT")
}

fn source<'a>(name: &'a Name, member: &str) -> Option<&'a str> {
    name.extra
        .get("metadata")?
        .get("source")?
        .get(member)?
        .as_str()
}

fn is_primary(name: &Name) -> bool {
    name.extra
        .get("metadata")
        .and_then(|metadata| metadata.get("primary"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// An undivided name, or none when it is blank.
pub(super) fn whole(display_name: &str) -> Option<Name> {
    (!display_name.trim().is_empty()).then(|| Name {
        display_name: None,
        given_name: Some(display_name.to_string()),
        family_name: None,
        extra: Map::new(),
    })
}

/// At most one name is written: `names` is a singleton for a contact, People
/// answers 400 to more, and a profile's names are not the contact's to write.
/// <https://developers.google.com/people/api/rest/v1/people/updateContact>
pub(super) fn patch(names: Option<&[Name]>, new: Option<&str>) -> NamePatch {
    let Some(replacement) = new.and_then(whole) else {
        return if names.unwrap_or_default().iter().any(is_own) {
            NamePatch::Clear
        } else {
            NamePatch::Unchanged
        };
    };
    let new = new.unwrap_or_default();
    let stored = pick(names);
    if stored.and_then(|name| name.display_name.as_deref()) == Some(new) {
        // The contact form sends every field back. This also keeps a profile's
        // name from being copied into a contact that has none.
        return NamePatch::Unchanged;
    }
    let renamed = stored
        .filter(|name| is_own(name))
        .and_then(|name| rename(name, new));
    NamePatch::Set(Box::new(renamed.unwrap_or(replacement)))
}

/// `stored` with the parts of `new`, or `None` when the whole name is new.
fn rename(stored: &Name, new: &str) -> Option<Name> {
    let parts = SLOTS.map(|(slot, _, kind)| NamePart {
        kind,
        text: text(stored, slot),
    });
    let changed = match edit(&parts, None, stored.display_name.as_deref(), new) {
        NameEdit::Unchanged | NameEdit::Keep => None,
        NameEdit::Part { index, text } => Some((index, text)),
        _ => return None,
    };
    let mut name = stored.clone();
    name.display_name = None;
    // Composed by People, about the entry, or free text of the old name.
    for member in ["displayNameLastFirst", "unstructuredName", "metadata"] {
        name.extra.remove(member);
    }
    // Spacing the user corrected can sit inside a part.
    for (index, (slot, _, _)) in SLOTS.into_iter().enumerate() {
        let words = parts[index].text.split_whitespace().collect::<Vec<_>>();
        set_text(&mut name, slot, words.join(" "));
    }
    if let Some((index, text)) = changed {
        let (slot, sound, _) = SLOTS[index];
        set_text(&mut name, slot, text);
        name.extra.remove(sound);
        name.extra.remove("phoneticFullName");
    }
    Some(name)
}

fn text<'a>(name: &'a Name, slot: &str) -> &'a str {
    match slot {
        "givenName" => name.given_name.as_deref(),
        "familyName" => name.family_name.as_deref(),
        _ => name.extra.get(slot).and_then(Value::as_str),
    }
    .unwrap_or_default()
}

fn set_text(name: &mut Name, slot: &str, text: String) {
    let text = (!text.is_empty()).then_some(text);
    match slot {
        "givenName" => name.given_name = text,
        "familyName" => name.family_name = text,
        _ => {
            name.extra.remove(slot);
            if let Some(text) = text {
                name.extra.insert(slot.to_string(), Value::String(text));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names(names: Value) -> Vec<Name> {
        serde_json::from_value(names).expect("names")
    }

    fn patched(stored: &[Name], new: Option<&str>) -> Value {
        match patch(Some(stored), new) {
            NamePatch::Unchanged => json!("unchanged"),
            NamePatch::Clear => json!("clear"),
            NamePatch::Set(name) => serde_json::to_value(name).expect("name"),
        }
    }

    #[test]
    fn a_rename_never_splits_a_name_or_repeats_a_part() {
        let stored = names(json!([{
            "displayName": "Dr. Jane Q Doe, Jr.", "displayNameLastFirst": "Doe, Jane Q",
            "unstructuredName": "Dr. Jane Q Doe, Jr.",
            "honorificPrefix": "Dr.", "givenName": "Jane", "middleName": "Q",
            "familyName": "Doe", "honorificSuffix": "Jr.",
            "phoneticGivenName": "jein", "phoneticFamilyName": "doh",
            "phoneticFullName": "jein doh",
            "metadata": {"primary": true, "source": {"type": "CONTACT", "id": "c1"}}
        }]));
        let parts = json!({
            "honorificPrefix": "Dr.", "givenName": "Jane", "middleName": "Q",
            "familyName": "Doe", "honorificSuffix": "Jr.",
            "phoneticGivenName": "jein", "phoneticFamilyName": "doh",
            "phoneticFullName": "jein doh"
        });
        let mut married = parts.clone();
        married["familyName"] = json!("Roe");
        for sound in ["phoneticFamilyName", "phoneticFullName"] {
            married.as_object_mut().expect("object").remove(sound);
        }
        let mut short = parts.clone();
        for member in ["middleName", "phoneticFullName"] {
            short.as_object_mut().expect("object").remove(member);
        }
        for (new, expected) in [
            (Some("Dr. Jane Q Doe, Jr."), json!("unchanged")),
            (Some("Dr. Jane Q Roe, Jr."), married),
            (Some("Dr. Jane Doe, Jr."), short),
            (Some("Dr. Jane  Q Doe, Jr."), parts),
            (Some("Acme Ltd"), json!({"givenName": "Acme Ltd"})),
            (None, json!("clear")),
            (Some(" "), json!("clear")),
        ] {
            assert_eq!(patched(&stored, new), expected, "{new:?}");
        }
        let spaced = names(json!([{"displayName": "Mary  Ann Doe",
            "givenName": "Mary  Ann", "familyName": "Doe"}]));
        assert_eq!(
            patched(&spaced, Some("Mary Ann Doe")),
            json!({"givenName": "Mary Ann", "familyName": "Doe"})
        );
        let free = names(json!([{"displayName": "Acme  Ltd", "unstructuredName": "Acme  Ltd"}]));
        assert_eq!(
            patched(&free, Some("Acme Ltd")),
            json!({"givenName": "Acme Ltd"})
        );
    }

    /// People promises no order, so neither the name shown nor the one edited
    /// can depend on it.
    #[test]
    fn the_contacts_own_name_is_shown_and_edited_in_any_order() {
        let entry = |kind: &str, id: &str, given: &str, primary: bool| {
            json!({"displayName": format!("{given} Doe"), "givenName": given,
                "familyName": "Doe",
                "metadata": {"primary": primary, "source": {"type": kind, "id": id}}})
        };
        let profile = entry("PROFILE", "p", "Janet", true);
        let first = entry("CONTACT", "a", "Jane", false);
        let second = entry("CONTACT", "b", "Jenny", false);
        for order in [
            json!([profile, first, second]),
            json!([second, first, profile]),
        ] {
            let stored = names(order);
            assert_eq!(shown(Some(&stored)), Some("Jane Doe"));
            assert_eq!(shown_in_directory(Some(&stored)), Some("Janet Doe"));
            assert_eq!(patched(&stored, Some("Jane Doe")), json!("unchanged"));
            assert_eq!(
                patched(&stored, Some("Jane Roe")),
                json!({"givenName": "Jane", "familyName": "Roe"})
            );
        }

        // A contact without a name of its own: the profile's is not copied,
        // cleared or edited, and a new name is the contact's first.
        let stored = names(json!([profile]));
        assert_eq!(shown(Some(&stored)), Some("Janet Doe"));
        for kept in [Some("Janet Doe"), None, Some("")] {
            assert_eq!(patched(&stored, kept), json!("unchanged"));
        }
        assert_eq!(
            patched(&stored, Some("Janet Roe")),
            json!({"givenName": "Janet Roe"})
        );
    }
}
