//! Edit the same entries that the shared card showed. Keep their wire ids
//! because other entries, including translations, can refer to them.

use super::{
    ContactAddress, ContactCardPatch, ContactEmail, ContactPhone, JmapContactCard, Shown, address,
    email_value, phone_value, photo_media_object, preferred, write_contact_kind,
};
use crate::core::patch::PatchPath;
use bifrost_types::contact::entries::{
    AddressChange, ContactEntry, is_blank, pair, rerank, settled, unchanged,
};
use serde_json::{Map, Value, json};

pub(super) type Entries = Map<String, Value>;

fn fresh(prefix: &str, mut taken: impl FnMut(&str) -> bool) -> String {
    for index in 0.. {
        let id = format!("{prefix}{index}");
        if !taken(&id) {
            return id;
        }
    }
    unreachable!()
}

/// A key for a new entry of a list the form edits. A row names its entry by
/// the key, so a key that was used before must not come back for another one.
pub(super) fn unused(prefix: &str, taken: impl Fn(&str) -> bool) -> String {
    loop {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).expect("operating system randomness");
        let id = format!("{prefix}{:016x}", u64::from_ne_bytes(bytes));
        if !taken(&id) {
            return id;
        }
    }
}

/// A list of entries with a rank each.
pub(super) trait Listed: ContactEntry {
    const LIST: &'static str;
    const PREFIX: &'static str;

    fn is_primary(&self) -> bool;
    fn set_primary(&mut self);
    fn value(&self) -> Value;
    /// Change `entry`, shown as `self`, to show `new`.
    fn edit(&self, new: &Self, entry: &mut Value);
}

impl Listed for ContactEmail {
    const LIST: &'static str = "emails";
    const PREFIX: &'static str = "e";

    fn is_primary(&self) -> bool {
        self.is_primary
    }

    fn set_primary(&mut self) {
        self.is_primary = true;
    }

    fn value(&self) -> Value {
        email_value(self)
    }

    fn edit(&self, new: &Self, entry: &mut Value) {
        if self.value != new.value {
            set(entry, "address", Some(json!(new.value)));
            set(entry, "email", None);
        }
        if self.kind != new.kind {
            write_contact_kind(entry, new.kind.as_deref(), false);
        }
    }
}

impl Listed for ContactPhone {
    const LIST: &'static str = "phones";
    const PREFIX: &'static str = "p";

    fn is_primary(&self) -> bool {
        self.is_primary
    }

    fn set_primary(&mut self) {
        self.is_primary = true;
    }

    fn value(&self) -> Value {
        phone_value(self)
    }

    fn edit(&self, new: &Self, entry: &mut Value) {
        if self.value != new.value {
            set(entry, "number", Some(json!(new.value)));
            set(entry, "phone", None);
        }
        if self.kind != new.kind {
            write_contact_kind(entry, new.kind.as_deref(), true);
        }
    }
}

impl Listed for ContactAddress {
    const LIST: &'static str = "addresses";
    const PREFIX: &'static str = "a";

    fn is_primary(&self) -> bool {
        self.is_primary
    }

    fn set_primary(&mut self) {
        self.is_primary = true;
    }

    fn value(&self) -> Value {
        address::value(self)
    }

    fn edit(&self, new: &Self, entry: &mut Value) {
        if self.kind != new.kind {
            let contexts = new.kind.as_ref().map(|kind| json!({ kind: true }));
            set(entry, "contexts", contexts);
        }
        if self.formatted != new.formatted {
            set(
                entry,
                "full",
                new.formatted.as_ref().map(|full| json!(full)),
            );
        }
        let change = AddressChange::between(self, new);
        if change.parts() {
            address::edit(entry, self, new);
        }
        // What the user was not shown goes with the part it describes.
        for (stale, member) in [
            (change.place, "coordinates"),
            (
                change.locality || change.region || change.country,
                "timeZone",
            ),
            (change.country, "countryCode"),
        ] {
            if stale {
                set(entry, member, None);
            }
        }
    }
}

pub(super) fn set(entry: &mut Value, member: &str, value: Option<Value>) {
    if let Some(entry) = entry.as_object_mut() {
        match value {
            Some(value) => entry.insert(member.to_string(), value),
            None => entry.remove(member),
        };
    }
}

/// Write the submitted rows onto the stored entries. A map has no order, so
/// one the user changed alone is not stored.
pub(super) fn patch_list<T: Listed>(
    out: &mut ContactCardPatch,
    card: &JmapContactCard,
    shown: Vec<Shown<T>>,
    new: &[T],
) {
    let (places, rows): (Vec<_>, Vec<_>) = shown
        .into_iter()
        .map(|shown| ((shown.key, shown.rank), shown.row))
        .unzip();
    if unchanged(&rows, new, false) {
        return;
    }
    let mut entries = card
        .property(T::LIST)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let pairs = pair(&rows, new);
    for (index, (key, _)) in places.iter().enumerate() {
        if !pairs.contains(&Some(index)) {
            entries.remove(key);
        }
    }
    let mut respelled = Vec::new();
    let mut written = Vec::new();
    for (row, pair) in new.iter().zip(pairs) {
        let (key, rank) = if let Some(index) = pair {
            let (key, rank) = &places[index];
            let before = entries[key].clone();
            rows[index].edit(row, &mut entries[key]);
            if T::LIST == ContactAddress::LIST && entries[key] != before {
                respelled.push(key.clone());
            }
            (key.clone(), *rank)
        } else {
            let key = unused(T::PREFIX, |key| entries.contains_key(key));
            entries.insert(key.clone(), row.value());
            (key, None)
        };
        written.push((key, rank, row.is_primary()));
    }
    // In the reader's order, which settles a tie.
    written.sort_by_key(|(key, _, _)| entries.keys().position(|entry| entry == key));
    let ranks = written.iter().map(|(_, rank, _)| *rank).collect::<Vec<_>>();
    let primary = written.iter().map(|row| row.2).collect::<Vec<_>>();
    if preferred(ranks.iter().copied()) != primary.iter().position(|primary| *primary) {
        for ((key, old, _), rank) in written.iter().zip(rerank(&ranks, &primary, None)) {
            if *old != rank {
                set(&mut entries[key], "pref", rank.map(|rank| json!(rank)));
            }
        }
    }
    write_changes(out, card, T::LIST, entries, &respelled);
}

/// A row the user emptied is an address they removed, with what it did not
/// show: a time zone alone would stay where they can neither see nor remove it.
pub(super) fn patch_addresses(
    out: &mut ContactCardPatch,
    card: &JmapContactCard,
    shown: Vec<Shown<ContactAddress>>,
    new: &[ContactAddress],
) {
    let new = new
        .iter()
        .map(settled)
        .filter(|row| !is_blank(row))
        .collect::<Vec<_>>();
    patch_list(out, card, shown, &new);
}

fn photo(entries: Option<&Entries>) -> Option<(&str, &str)> {
    entries?.iter().find_map(|(id, value)| {
        if value.get("kind")?.as_str()? != "photo" {
            return None;
        }
        Some((id.as_str(), value.get("uri")?.as_str()?))
    })
}

pub(super) fn read_photo(entries: Option<&Entries>) -> Option<String> {
    photo(entries).map(|(_, text)| text.to_owned())
}

pub(super) fn patch_photo(out: &mut ContactCardPatch, card: &JmapContactCard, new: Option<&str>) {
    let stored = card.property("media").and_then(Value::as_object);
    let shown = photo(stored);
    if shown.map(|(_, text)| text) == new {
        return;
    }
    let mut entries = stored.cloned().unwrap_or_default();
    match (shown, new) {
        (Some((id, _)), Some(text)) => entries[id]["uri"] = json!(text),
        (Some((id, _)), None) => {
            entries.remove(id);
        }
        (None, Some(text)) => {
            let id = fresh("photo", |id| entries.contains_key(id));
            entries.insert(id, photo_media_object(text));
        }
        (None, None) => return,
    }
    write_changes(out, card, "media", entries, &[]);
}

fn note<'a>(
    owner: super::Owner<'_>,
    entries: Option<&'a Entries>,
    target: Option<&bifrost_types::ContactEntryId>,
) -> Option<(&'a str, &'a str)> {
    entries?.iter().find_map(|(key, value)| {
        let text = value.get("note")?.as_str()?;
        target
            .is_none_or(|id| owner.entry("notes", key).same_entry(id))
            .then_some((key.as_str(), text))
    })
}

pub(super) fn read_note(
    owner: super::Owner<'_>,
    entries: Option<&Entries>,
) -> Option<bifrost_types::ContactNote> {
    let (key, text) = note(owner, entries, None)?;
    Some(bifrost_types::ContactNote {
        id: Some(owner.entry("notes", key)),
        text: text.into(),
    })
}

pub(super) fn patch_note(
    out: &mut ContactCardPatch,
    owner: super::Owner<'_>,
    card: &JmapContactCard,
    edit: &bifrost_types::ContactNoteEdit,
) -> Result<(), super::EntryGone> {
    // Another note may now sort first. A user retrying a clear expects
    // only the note they saw to go, even without a version precondition.
    let stored = card.notes();
    let shown = note(owner, stored, edit.id());
    // Emptying a note removes it, but one stored empty was not edited.
    let echoed = matches!((edit, shown), (bifrost_types::ContactNoteEdit::Set(note), Some((_, text)))
        if note.text == text);
    if echoed || shown.map(|(_, text)| text) == edit.text() {
        return Ok(());
    }
    let mut entries = stored.cloned().unwrap_or_default();
    match (shown, edit.text()) {
        (Some((key, _)), Some(text)) => entries[key]["note"] = json!(text),
        (Some((key, _)), None) => {
            entries.remove(key);
        }
        (None, Some(_)) if edit.id().is_some() => return Err(super::EntryGone::Note),
        (None, Some(text)) => {
            let key = unused("n", |key| entries.contains_key(key));
            entries.insert(key, json!({"@type":"Note","note":text}));
        }
        (None, None) => return Ok(()),
    }
    write_changes(out, card, "notes", entries, &[]);
    Ok(())
}

/// `respelled` are the entries whose every translation is stale.
pub(super) fn write_changes(
    out: &mut ContactCardPatch,
    card: &JmapContactCard,
    key: &str,
    entries: Entries,
    respelled: &[String],
) {
    let stored = card.property(key).and_then(Value::as_object);
    if stored.map_or(entries.is_empty(), |old| old == &entries) {
        return;
    }
    let new = if entries.is_empty() {
        Value::Null
    } else {
        Value::Object(entries)
    };
    let old = card.property(key).unwrap_or(&Value::Null);
    // A translation of an edited member is stale, and a path that leads
    // nowhere invalidates them all (RFC 9553 section 1.4.3).
    let holds = |path: &str| {
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        [old, &new]
            .into_iter()
            .all(|value| match value.pointer(parent) {
                Some(Value::Object(_)) => true,
                Some(Value::Array(_)) => value.pointer(path).is_some(),
                _ => false,
            })
            && old.pointer(path) == new.pointer(path)
            && !respelled
                .iter()
                .any(|entry| path.split('/').nth(1) == Some(entry))
    };
    // Compose with any earlier rename.
    for (language, translations) in card
        .property("localizations")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let path = PatchPath::new(["localizations", language]).into_string();
        let Some(current) = out
            .properties
            .get(&path)
            .unwrap_or(translations)
            .as_object()
        else {
            continue;
        };
        let mut kept = current.clone();
        kept.retain(|pointer, _| {
            let Some(suffix) = pointer.strip_prefix(key) else {
                return true;
            };
            if suffix.is_empty() {
                return false;
            }
            !suffix.starts_with('/') || holds(suffix)
        });
        if kept.len() != current.len() {
            out.set_property(
                path,
                if kept.is_empty() {
                    Value::Null
                } else {
                    Value::Object(kept)
                },
            );
        }
    }
    out.set_property(key, new);
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::EntryGone;
    use super::super::address::component as address_component;
    use super::super::{contact_from_jmap, jmap_patch_from_contact_patch};
    use super::*;
    use bifrost_types::{ContactCard, ContactPatch};

    pub(in super::super) fn patched(
        read: &Value,
        stored: &Value,
        change: impl Fn(&mut ContactCard),
    ) -> Result<Value, EntryGone> {
        let card = |value: &Value| {
            let mut properties = value.as_object().expect("card").clone();
            properties.insert("id".to_string(), json!("c1"));
            JmapContactCard { properties }
        };
        let mut form = contact_from_jmap("a", card(read));
        change(&mut form);
        let patch = ContactPatch {
            emails: Some(form.emails.clone()),
            phones: Some(form.phones.clone()),
            organizations: Some(form.organizations.clone()),
            addresses: Some(form.addresses.clone()),
            ..ContactPatch::default()
        };
        let out = jmap_patch_from_contact_patch("a", &patch, &card(stored))?;
        Ok(Value::Object(out.properties))
    }

    /// The card with a patch written to it.
    pub(in super::super) fn written(stored: &Value, patch: &Value) -> Value {
        let mut card = stored.clone();
        for (path, value) in patch.as_object().expect("patch") {
            let (at, key) = path.rsplit_once('/').unwrap_or(("", path));
            let at = if at.is_empty() {
                &mut card
            } else {
                &mut card[at]
            };
            set(
                at,
                key,
                Some(value.clone()).filter(|value| !value.is_null()),
            );
        }
        card
    }

    /// Edit the card as a form does and return what is written.
    fn edit(stored: &Value, change: impl Fn(&mut ContactCard)) -> Value {
        patched(stored, stored, change).expect("no title moved")
    }

    #[test]
    fn an_edit_keeps_ids_ranks_and_the_labels_not_shown() {
        let stored = json!({
            "phones": {
                "x": {"number": "1", "features": {"mobile": true, "text": true},
                    "contexts": {"work": true}, "pref": 3, "vendor": 7},
                "y": {"number": "2", "label": "Hut", "contexts": {"private": true}, "pref": 3},
                "z": {"number": "3"},
                "junk": {"features": {"fax": true}}
            },
            "localizations": {"fr": {
                "phones/y/label": "Hutte", "phones/x/label": "Travail", "phones/z/label": "Trois"
            }}
        });
        assert_eq!(edit(&stored, |_| {}), json!({}));
        assert_eq!(edit(&stored, |card| card.phones.reverse()), json!({}));

        // junk is not shown, and x, y and z follow in key order.
        let write = |change: fn(&mut ContactCard)| edit(&stored, change);
        let mut expected = stored["phones"].clone();
        expected["z"]["number"] = json!("4");
        assert_eq!(
            write(|card| card.phones[2].value = "4".into()),
            json!({"phones": expected})
        );
        for (kind, x) in [
            (
                Some("fax"),
                json!({"features": {"fax": true}, "contexts": {"work": true}}),
            ),
            (Some("private"), json!({"contexts": {"private": true}})),
            (Some("home"), json!({"label": "home"})),
            (None, json!({})),
        ] {
            let mut expected = stored["phones"].clone();
            expected["x"] = json!({"number": "1", "pref": 3, "vendor": 7});
            for (member, value) in x.as_object().expect("members") {
                expected["x"][member] = value.clone();
            }
            let out = edit(&stored, |card| {
                card.phones[0].kind = kind.map(str::to_string);
            });
            assert_eq!(out["phones"], expected, "{kind:?}");
        }
        // The new primary leads, and the others stay in order.
        let out = write(|card| {
            card.phones[0].is_primary = false;
            card.phones[2].is_primary = true;
        });
        let ranks = ["x", "y", "z"].map(|key| out["phones"][key]["pref"].clone());
        assert_eq!(ranks, [json!(3), json!(3), json!(1)]);
        // Nothing the user saw as not primary becomes it.
        let out = write(|card| {
            card.phones.remove(0);
        });
        assert_eq!(
            out,
            json!({
                "phones": {"y": {"number": "2", "label": "Hut", "contexts": {"private": true}},
                    "z": {"number": "3"}, "junk": {"features": {"fax": true}}},
                "localizations/fr": {"phones/y/label": "Hutte", "phones/z/label": "Trois"}
            })
        );
    }

    #[test]
    fn a_new_row_is_a_new_entry() {
        let stored = json!({"emails": {
            "e0": {"address": "a@x", "contexts": {"work": true}, "vendor": 1},
            "e1": {"address": "b@x"}
        }});
        let out = edit(&stored, |card| {
            card.emails[0].id = None;
            card.emails[0].kind = None;
        });
        let emails = out["emails"].as_object().expect("emails");
        assert_eq!(emails.len(), 2);
        assert!(!emails.contains_key("e0"));
        assert_eq!(emails["e1"], json!({"address": "b@x"}));
        assert!(
            emails
                .values()
                .any(|email| *email == json!({"@type": "EmailAddress", "address": "a@x"}))
        );
        // The values exchanged, the entries stay.
        let out = edit(&stored, |card| {
            card.emails[0].value = "b@x".into();
            card.emails[1].value = "a@x".into();
        });
        assert_eq!(
            out,
            json!({"emails": {
                "e0": {"address": "b@x", "contexts": {"work": true}, "vendor": 1},
                "e1": {"address": "a@x"}
            }})
        );
    }

    #[test]
    fn an_address_edit_touches_the_component_it_is_about() {
        let part = |kind: &str, value: &str| json!({"kind": kind, "value": value, "phonetic": "p"});
        let components = [
            part("number", "12"),
            part("name", "Main"),
            part("apartment", "4"),
            part("locality", "Oslo"),
            part("country", "Norway"),
        ];
        let stored = json!({
            "addresses": {
                "a": {"components": components,
                    "full": "12 Main 4, Oslo", "coordinates": "geo:1,2", "timeZone": "Europe/Oslo",
                    "countryCode": "NO", "contexts": {"work": true, "billing": true}},
                "b": {"coordinates": "geo:3,4", "pref": 2}
            },
            "localizations": {"fr": {"addresses/a/phoneticSystem": "x", "addresses/b/full": "y"}}
        });
        let kept = json!({"addresses/b/full": "y"});
        let write = |change: fn(&mut ContactAddress)| {
            let out = edit(&stored, |card| change(&mut card.addresses[0]));
            assert_eq!(out["addresses"]["b"], stored["addresses"]["b"]);
            assert_eq!(out["localizations/fr"], kept);
            out["addresses"]["a"].clone()
        };
        let expect = |edit: &dyn Fn(&mut Value), gone: &[&str]| {
            let mut address = stored["addresses"]["a"].clone();
            edit(&mut address);
            for member in gone {
                set(&mut address, member, None);
            }
            address
        };
        let fresh = |kind: &str, value: &str| json!({"kind": kind, "value": value});
        assert_eq!(
            write(|address| address.street[0] = "14".into()),
            expect(
                &|address| address["components"][0] = fresh("number", "14"),
                &["full", "coordinates"]
            )
        );
        assert_eq!(
            write(|address| address.locality = Some("Malmo".into())),
            expect(
                &|address| address["components"][3] = fresh("locality", "Malmo"),
                &["full", "coordinates", "timeZone"]
            )
        );
        assert_eq!(
            write(|address| address.country = None),
            expect(
                &|address| {
                    address["components"].as_array_mut().expect("array").pop();
                },
                &["full", "coordinates", "timeZone", "countryCode"]
            )
        );
        // A line keeps its kind wherever it goes, and one added in the street
        // is in order there.
        assert_eq!(
            write(|address| address.street = ["Main", "12", "4", "Rear"].map(String::from).into()),
            expect(
                &|address| {
                    let [number, name, apartment, locality, country] = components.clone();
                    let rear = address_component("name", "Rear");
                    address["components"] =
                        json!([name, number, apartment, rear, locality, country]);
                },
                &["full", "coordinates"]
            )
        );
        // What stays keeps its place among the other parts.
        let lines = |lines: &[&str]| lines.iter().map(ToString::to_string).collect::<Vec<_>>();
        let spread = json!({"addresses": {"a": {"isOrdered": true, "components":
            [part("number", "12"), part("locality", "Oslo"), part("name", "Main")]}}});
        let out = edit(&spread, |card| {
            card.addresses[0].street.remove(0);
        });
        assert_eq!(
            out["addresses"]["a"],
            json!({"isOrdered": true, "components": [part("locality", "Oslo"), part("name", "Main")]})
        );
        let out = edit(&spread, |card| card.addresses[0].street.reverse());
        assert_eq!(out["addresses"]["a"]["isOrdered"], json!(false));
        let near = json!({"addresses": {"a": {"isOrdered": true, "defaultSeparator": "\n",
            "components": [part("number", "12"), part("name", "Main"), part("locality", "Oslo"),
            part("apartment", "4")]}}});
        let out = edit(&near, |card| {
            assert_eq!(card.addresses[0].street, lines(&["12", "Main", "4"]));
            card.addresses[0].street.swap(0, 1);
        });
        assert_eq!(
            out["addresses"]["a"],
            json!({"isOrdered": true, "defaultSeparator": "\n", "components": [
                part("name", "Main"), part("number", "12"), part("locality", "Oslo"),
                part("apartment", "4")]})
        );
        // The place of a new part is unknown.
        let added = write(|address| address.region = Some("Viken".into()));
        assert_eq!(added["components"][5], address_component("region", "Viken"));
        assert_eq!(added["isOrdered"], json!(false));
        assert!(added.get("defaultSeparator").is_none());
        // The label the user set is the only one it has.
        assert_eq!(
            edit(&stored, |card| card.addresses[0].kind =
                Some("private".into()))["addresses"]["a"],
            expect(
                &|address| address["contexts"] = json!({"private": true}),
                &[]
            )
        );
    }

    #[test]
    fn an_address_cleared_of_all_it_showed_is_removed() {
        let stored = json!({"addresses": {
            "a": {"full": "Oslo", "contexts": {"work": true}},
            "b": {"full": "Bergen"}
        }});
        let clear = |card: &mut ContactCard| card.addresses[0].formatted = None;
        let left = json!({"addresses": {"b": {"full": "Bergen"}}});
        assert_eq!(edit(&stored, clear), left);
        // Made again, or against a card that lost it, it does nothing.
        assert_eq!(patched(&stored, &left, clear).expect("patch"), json!({}));
    }

    /// An update can be made twice, when only its answer was lost.
    #[test]
    fn an_edit_made_again_changes_nothing() {
        let stored = json!({
            "emails": {"e": {"address": "a@x"}},
            "addresses": {"a": {"full": "Main, Oslo", "components": [
                {"kind": "name", "value": "Main"}, {"kind": "locality", "value": "Oslo"}]}},
            "organizations": {"o": {"name": "Acme"}},
            "titles": {"t1": {"name": "Clerk", "organizationId": "o"},
                "t2": {"name": "Buyer", "organizationId": "o"}}
        });
        let change = |card: &mut ContactCard| {
            card.emails[0].value = "b@x".into();
            card.addresses[0].locality = Some("Bergen".into());
            card.organizations[0].title = None;
        };
        let mut once = stored.clone();
        for (key, value) in edit(&stored, change).as_object().expect("patch") {
            once[key] = value.clone();
        }
        assert_eq!(once["titles"].as_object().expect("titles").len(), 1);
        assert!(once["addresses"]["a"].get("full").is_none());
        assert_eq!(patched(&stored, &once, change).expect("patch"), json!({}));
    }

    #[test]
    fn a_line_of_an_unknown_kind_keeps_it_and_one_without_gets_one() {
        let stored = json!({"addresses": {"a": {"components": [
            {"kind": "future", "value": "Pod 7", "vendor": 1}, "junk", {"value": "Dock"},
            {"kind": 3, "value": "Gate"}]}}});
        let write = |line: usize| {
            let out = edit(&stored, |card| {
                card.addresses[0].street[line] = "New".into();
            });
            out["addresses"]["a"]["components"].clone()
        };
        // Each beside its place among the components.
        for (line, at, kind) in [(0, 0, "future"), (1, 2, "name"), (2, 3, "name")] {
            let mut expected = stored["addresses"]["a"]["components"].clone();
            expected[at]["kind"] = json!(kind);
            expected[at]["value"] = json!("New");
            assert_eq!(write(line), expected);
        }
    }

    #[test]
    fn a_role_is_not_a_job_title() {
        let role = json!({"name": "Project lead", "kind": "role", "organizationId": "o"});
        for kind in [json!("role"), json!("future"), json!(null)] {
            let mut stored =
                json!({"organizations": {"o": {"name": "Acme"}}, "titles": {"a": role}});
            stored["titles"]["a"]["kind"] = kind;
            assert_eq!(
                edit(&stored, |card| assert_eq!(
                    card.organizations[0].title,
                    None
                )),
                json!({})
            );
            let out = edit(&stored, |card| {
                card.organizations[0].title = Some("Clerk".into());
            });
            let titles = out["titles"].as_object().expect("titles");
            assert_eq!(titles.len(), 2);
            assert_eq!(titles["a"], stored["titles"]["a"]);
            stored["titles"] = out["titles"].clone();
            edit(&stored, |card| {
                assert_eq!(card.organizations[0].title.as_deref(), Some("Clerk"));
            });
        }
        let stored = json!({"organizations": {"o": {"name": "Acme"}},
            "titles": {"a": role, "b": {"name": "Clerk", "organizationId": "o"}}});
        let out = edit(&stored, |card| {
            assert_eq!(card.organizations[0].title.as_deref(), Some("Clerk"));
            card.organizations[0].title = None;
        });
        assert_eq!(out, json!({"titles": {"a": role}}));
        // The title became a role since the read, and the company is alone.
        let mut changed = stored.clone();
        changed["titles"]["b"]["kind"] = json!("role");
        assert!(
            patched(&stored, &changed, |card| {
                card.organizations[0].title = Some("Manager".into());
            })
            .is_err()
        );
    }
}
