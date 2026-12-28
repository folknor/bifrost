//! The `name` of a JSContact card (RFC 9553 section 2.2.1) as one display name,
//! and what a new display name does to it. `bifrost_types::contact::name`
//! decides which component a rename touches; a name that is none of them is
//! written as `full` alone.

use bifrost_types::contact::name::{
    NameEdit, NamePart, NamePartKind, NameSegment, compose, compose_listed, edit,
};
use serde_json::{Map, Value, json};

use crate::contact_card::{ContactCard as JmapContactCard, ContactCardPatch};
use crate::core::patch::PatchPath;

/// The members of a `Name` that spell it. Any other member is not the name's
/// spelling and outlives a rename.
const SPELLING: [&str; 7] = [
    "components",
    "isOrdered",
    "defaultSeparator",
    "sortAs",
    "phoneticSystem",
    "phoneticScript",
    // Not in the RFC, but read as a last resort.
    "given",
];

pub(super) fn object(display_name: &str) -> Map<String, Value> {
    let mut name = Map::new();
    name.insert("@type".to_string(), json!("Name"));
    name.insert("full".to_string(), json!(display_name));
    name
}

/// The name a card shows: `full`, else its components. A card needs only one
/// of the two.
pub(super) fn display(name: Option<&Map<String, Value>>) -> Option<String> {
    let name = name?;
    let member = |member: &str| {
        name.get(member)
            .and_then(Value::as_str)
            .map(ToString::to_string)
    };
    [
        member("full"),
        Some(Components::read(name).compose()),
        member("given"),
    ]
    .into_iter()
    .flatten()
    .find(|name| !name.trim().is_empty())
}

struct Components<'a> {
    parts: Vec<NamePart<'a>>,
    /// The index of each part in `components`.
    at: Vec<usize>,
    /// The spelling of an ordered name.
    listed: Option<Vec<NameSegment<'a>>>,
}

impl<'a> Components<'a> {
    fn read(name: &'a Map<String, Value>) -> Self {
        let ordered = name.get("isOrdered") == Some(&Value::Bool(true));
        let between = name
            .get("defaultSeparator")
            .and_then(Value::as_str)
            .unwrap_or(" ");
        let mut parts = Vec::new();
        let mut at = Vec::new();
        let mut listed = Vec::new();
        for (index, component) in components(name).iter().enumerate() {
            let Some(text) = component.get("value").and_then(Value::as_str) else {
                continue;
            };
            let kind = component.get("kind").and_then(Value::as_str);
            if kind == Some("separator") {
                listed.push(NameSegment::Separator(text));
                continue;
            }
            if matches!(
                listed.last(),
                Some(NameSegment::Part(_) | NameSegment::Opaque(_))
            ) {
                listed.push(NameSegment::Separator(between));
            }
            let Some(kind) = kind.and_then(part_kind) else {
                listed.push(NameSegment::Opaque(text));
                continue;
            };
            listed.push(NameSegment::Part(parts.len()));
            parts.push(NamePart { kind, text });
            at.push(index);
        }
        Self {
            parts,
            at,
            listed: ordered.then_some(listed),
        }
    }

    fn compose(&self) -> String {
        match &self.listed {
            Some(listed) => compose_listed(&self.parts, listed),
            None => compose(&self.parts),
        }
    }
}

fn components(name: &Map<String, Value>) -> &[Value] {
    name.get("components")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn part_kind(kind: &str) -> Option<NamePartKind> {
    Some(match kind {
        "title" => NamePartKind::Prefix,
        "given" => NamePartKind::Given,
        "given2" => NamePartKind::Middle,
        "surname" => NamePartKind::Family,
        "surname2" => NamePartKind::SecondFamily,
        "generation" => NamePartKind::Generation,
        "credential" => NamePartKind::Suffix,
        _ => return None,
    })
}

/// Write the new display name `new` onto `card`, unless it is the one the card
/// shows: the contact form sends every field back, and a user who edited a
/// phone number expects the name, its components and its translations to stay.
pub(super) fn patch(out: &mut ContactCardPatch, card: &JmapContactCard, new: Option<&str>) {
    let stored = card.name();
    match new.filter(|name| !name.trim().is_empty()) {
        None => {
            if card.property("name").is_none_or(Value::is_null) {
                return;
            }
            out.set_property("name", Value::Null);
        }
        Some(new) => {
            let shown = display(stored);
            if shown.as_deref() == Some(new) {
                return;
            }
            out.name(renamed(stored, shown.as_deref(), new));
        }
    }
    // They spell the old name in other languages, and their paths can lead
    // into components that are gone, which makes the card invalid (RFC 9553
    // section 2.7.1).
    let localizations = card.property("localizations").and_then(Value::as_object);
    for (language, stored) in localizations.into_iter().flatten() {
        let Some(stored) = stored.as_object() else {
            continue;
        };
        let mut kept = stored.clone();
        kept.retain(|path, _| path != "name" && !path.starts_with("name/"));
        if kept.len() == stored.len() {
            continue;
        }
        let kept = if kept.is_empty() {
            Value::Null
        } else {
            Value::Object(kept)
        };
        out.set_property(PatchPath::new(["localizations", language]), kept);
    }
}

fn renamed(
    stored: Option<&Map<String, Value>>,
    shown: Option<&str>,
    new: &str,
) -> Map<String, Value> {
    let mut name = stored.cloned().unwrap_or_default();
    let read = Components::read(&name);
    let edited = match edit(&read.parts, read.listed.as_deref(), shown, new) {
        NameEdit::Unchanged | NameEdit::Keep => Some(components(&name).to_vec()),
        NameEdit::Part { index, text } => {
            let at = read.at[index];
            if text.is_empty() {
                without(&name, at, new)
            } else {
                let mut components = components(&name).to_vec();
                components[at]["value"] = Value::String(text);
                if let Some(component) = components[at].as_object_mut() {
                    component.remove("phonetic");
                }
                Some(components)
            }
        }
        _ => None,
    };
    match edited {
        Some(components) => {
            name.insert("components".to_string(), Value::Array(components));
            // Neither is a component, and both spell the old name.
            name.remove("sortAs");
            name.remove("given");
        }
        None => {
            for member in SPELLING {
                name.remove(member);
            }
        }
    }
    name.extend(object(new));
    name
}

/// The components without the one at `at`. In an ordered name one of the
/// separators beside it goes too, whichever leaves the name spelling `new`;
/// `None` when neither does.
fn without(name: &Map<String, Value>, at: usize, new: &str) -> Option<Vec<Value>> {
    let stored = components(name);
    let remove = |range: std::ops::RangeInclusive<usize>| {
        let mut components = stored.to_vec();
        components.drain(range);
        components
    };
    let is_separator = |index: usize| {
        stored
            .get(index)
            .is_some_and(|component| component["kind"] == "separator")
    };
    let before = at.checked_sub(1).filter(|index| is_separator(*index));
    let after = Some(at + 1).filter(|index| is_separator(*index));
    if Components::read(name).listed.is_none() || (before.is_none() && after.is_none()) {
        return Some(remove(at..=at));
    }
    [
        before.map(|before| before..=at),
        after.map(|after| at..=after),
        // A separator can stay beside a component it was not written for, but
        // not beside another separator or at an end.
        (before.is_none() != after.is_none() && at > 0 && at + 1 < stored.len()).then_some(at..=at),
    ]
    .into_iter()
    .flatten()
    .map(remove)
    .find(|components| {
        let mut name = name.clone();
        name.insert("components".to_string(), Value::Array(components.clone()));
        let spelled = Components::read(&name).compose();
        spelled.split_whitespace().eq(new.split_whitespace())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(value: Value) -> JmapContactCard {
        JmapContactCard {
            properties: serde_json::from_value(value).expect("object"),
        }
    }

    fn component(kind: &str, value: &str) -> Value {
        json!({"@type": "NameComponent", "kind": kind, "value": value})
    }

    fn patched(card: &JmapContactCard, new: Option<&str>) -> Value {
        let mut out = ContactCardPatch::default();
        patch(&mut out, card, new);
        Value::Object(out.properties)
    }

    #[test]
    fn a_name_reads_from_full_or_from_its_components() {
        let parts = json!([
            component("surname", "Doe"),
            component("given", "Jane"),
            component("title", "Dr."),
            component("x-clan", "Mac"),
        ]);
        let ordered = json!([
            component("surname", "Doe"),
            component("separator", ", "),
            component("title", "Dr."),
            component("given", "Jane"),
        ]);
        for (name, expected) in [
            (
                json!({"full": "J. Doe", "components": parts}),
                Some("J. Doe"),
            ),
            (json!({"components": parts}), Some("Dr. Jane Doe")),
            (
                json!({"full": " ", "components": parts}),
                Some("Dr. Jane Doe"),
            ),
            (
                json!({"components": ordered, "isOrdered": true}),
                Some("Doe, Dr. Jane"),
            ),
            (
                json!({"components": ordered, "isOrdered": true, "defaultSeparator": ""}),
                Some("Doe, Dr.Jane"),
            ),
            (json!({"given": "Jane"}), Some("Jane")),
            (json!({"full": "", "components": [{"kind": "given"}]}), None),
            (json!({}), None),
        ] {
            let name = name.as_object().expect("object");
            assert_eq!(display(Some(name)).as_deref(), expected, "{name:?}");
        }
    }

    #[test]
    fn a_rename_keeps_the_components_it_does_not_touch() {
        let given = json!({"kind": "given", "value": "Jane", "phonetic": "jein"});
        let surname = json!({"kind": "surname", "value": "Doe", "phonetic": "doh", "x-id": 7});
        let stored = json!({"id": "c1", "name": {
            "@type": "Name", "components": [given, component("given2", "Q"), surname],
            "sortAs": {"surname": "Doe"}, "given": "Jane", "phoneticSystem": "ipa", "x-note": "keep",
        }});
        let stored = card(stored);
        let name = |full: &str, components: Value| {
            json!({"name": {"@type": "Name", "full": full, "components": components,
                "phoneticSystem": "ipa", "x-note": "keep"}})
        };

        // The composed name sent back is no rename, and is not written as
        // `full` either.
        assert_eq!(patched(&stored, Some("Jane Q Doe")), json!({}));
        let roe = json!({"kind": "surname", "value": "Roe", "x-id": 7});
        for (new, expected) in [
            (
                "Jane Q Roe",
                name("Jane Q Roe", json!([given, component("given2", "Q"), roe])),
            ),
            ("Jane Doe", name("Jane Doe", json!([given, surname]))),
            (
                "Doe, Jane Q",
                name(
                    "Doe, Jane Q",
                    json!([given, component("given2", "Q"), surname]),
                ),
            ),
            (
                "Acme Ltd",
                json!({"name": {"@type": "Name", "full": "Acme Ltd", "x-note": "keep"}}),
            ),
        ] {
            assert_eq!(patched(&stored, Some(new)), expected, "{new}");
        }
        for blank in [None, Some(""), Some("  ")] {
            assert_eq!(patched(&stored, blank), json!({"name": null}));
            assert_eq!(patched(&card(json!({"id": "c1"})), blank), json!({}));
        }
        assert_eq!(
            patched(&card(json!({"id": "c1"})), Some("Ada")),
            json!({"name": {"@type": "Name", "full": "Ada"}})
        );
    }

    /// The separator that goes with a component is the one that leaves the
    /// name the user typed.
    #[test]
    fn a_component_leaves_an_ordered_name_with_one_separator() {
        let doe = component("surname", "Doe");
        let title = component("title", "Dr.");
        let jane = component("given", "Jane");
        let q = component("given2", "Q");
        let comma = component("separator", ", ");
        let dash = component("separator", "-");
        let space = component("separator", " ");
        for (components, new, expected) in [
            (
                json!([doe, comma, title, space, jane]),
                "Doe, Jane",
                Some(json!([doe, comma, jane])),
            ),
            (
                json!([jane, dash, q, space, doe]),
                "Jane Doe",
                Some(json!([jane, space, doe])),
            ),
            (json!([jane, q, doe]), "Jane Doe", Some(json!([jane, doe]))),
            // Two separators cannot stay side by side, nor one at the end.
            (json!([jane, comma, q, comma, doe]), "Jane, , Doe", None),
            (json!([jane, comma, q]), "Jane,", None),
            // Neither separator is the one typed.
            (json!([jane, dash, q, dash, doe]), "Jane Doe", None),
        ] {
            let stored = card(json!({"name": {"isOrdered": true, "components": components}}));
            let name = &patched(&stored, Some(new))["name"];
            assert_eq!(name.get("components"), expected.as_ref(), "{components}");
            assert_eq!(name["full"], new);
        }
    }

    #[test]
    fn a_rename_drops_the_translations_of_the_old_name_alone() {
        let stored = card(json!({
            "name": {"full": "Jane Doe"},
            "localizations": {
                "ja/x": {"name/full": "old", "titles/t1/name": "kept"},
                "fr": {"name": {"full": "old"}, "name/sortAs/surname": "old"},
                "de": {"titles/t1/name": "kept"}
            }
        }));
        let localizations = json!({
            "localizations/ja~1x": {"titles/t1/name": "kept"},
            "localizations/fr": null
        });
        for new in [Some("Jane Roe"), None] {
            let mut patch = patched(&stored, new);
            patch.as_object_mut().expect("object").remove("name");
            assert_eq!(patch, localizations);
        }
        assert_eq!(patched(&stored, Some("Jane Doe")), json!({}));
    }
}
