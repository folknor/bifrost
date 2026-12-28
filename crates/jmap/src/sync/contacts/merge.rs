//! Edit the same entries that the shared card showed. Keep their wire ids
//! because other entries, including translations, can refer to them.

use super::{
    ContactAddress, ContactCardPatch, ContactEmail, ContactOrganization, ContactPhone,
    JmapContactCard, Owner, Shown, address_component, address_value, email_value, is_separator,
    phone_value, photo_media_object, preferred, scalars, street_line, write_contact_kind,
};
use crate::core::patch::PatchPath;
use bifrost_types::contact::entries::{
    AddressChange, ContactEntry, pair, pair_lines, rerank, settled, unchanged,
};
use serde_json::{Map, Value, json};

type Entries = Map<String, Value>;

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
fn unused(prefix: &str, taken: impl Fn(&str) -> bool) -> String {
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
        address_value(self)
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
            edit_components(entry, self, new);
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

fn set(entry: &mut Value, member: &str, value: Option<Value>) {
    if let Some(entry) = entry.as_object_mut() {
        match value {
            Some(value) => entry.insert(member.to_string(), value),
            None => entry.remove(member),
        };
    }
}

/// Whether an address has one of the members it needs (RFC 9553 section
/// 2.5.1).
pub(super) fn has_place(address: &Value) -> bool {
    [
        "components",
        "coordinates",
        "countryCode",
        "full",
        "timeZone",
    ]
    .iter()
    .any(|member| address.get(member).is_some())
}

/// A component, and where it stood among the parts of the stored address.
type Part = (Option<usize>, Value);

/// Take the separators out. The second list has those ahead of each part, and
/// last those after them all.
fn parts(components: Vec<Value>) -> (Vec<Part>, Vec<Vec<Value>>) {
    let mut parts = Vec::new();
    let mut gaps = vec![Vec::new()];
    for component in components {
        if is_separator(&component) {
            gaps[parts.len()].push(component);
        } else {
            parts.push((Some(parts.len()), component));
            gaps.push(Vec::new());
        }
    }
    (parts, gaps)
}

/// Put each separator back between the two parts it was written for. Beside
/// another part it would say something nobody wrote: the hyphen between a block
/// and a number does not join the block to the street name. Where two parts
/// changed places, a space still fits, and the " #" ahead of an apartment does
/// not. Elsewhere `defaultSeparator` applies.
fn separated(parts: Vec<Part>, gaps: &[Vec<Value>]) -> Vec<Value> {
    let end = gaps.len() - 1;
    let last = parts.len();
    let mut out = Vec::new();
    // Counted from 1, with the start of the address as 0.
    let mut before = Some(0);
    for (index, (origin, component)) in parts.into_iter().enumerate() {
        let origin = origin.map(|origin| origin + 1);
        if let Some((before, origin)) = before.zip(origin) {
            if before + 1 == origin {
                out.extend_from_slice(&gaps[before]);
            } else if origin + 1 == before {
                let gap = &gaps[origin];
                let blank = |separator: &Value| {
                    separator["value"]
                        .as_str()
                        .is_some_and(|text| text.trim().is_empty())
                };
                if gap.iter().all(blank) {
                    out.extend_from_slice(gap);
                }
            }
        }
        out.push(component);
        before = origin;
        if index + 1 == last && origin == Some(end) {
            out.extend_from_slice(&gaps[end]);
        }
    }
    out
}

/// Change the components of the parts that differ, each in its place and with
/// its kind.
fn edit_components(entry: &mut Value, old: &ContactAddress, new: &ContactAddress) {
    let (mut components, gaps) = parts(
        entry
            .get("components")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    );
    // Joined in order they spell the address. A new one has no known place.
    let mut unplaced = false;
    if old.street != new.street {
        let is_street = |(_, component): &Part| street_line(component).is_some();
        let stored = components
            .iter()
            .filter(|component| is_street(component))
            .cloned()
            .collect::<Vec<_>>();
        let pairs = pair_lines(&old.street, &new.street);
        // The number of other components ahead of each: equal between two
        // that no other component stands between.
        let ahead = components
            .iter()
            .enumerate()
            .filter(|(_, component)| is_street(component))
            .enumerate()
            .map(|(slot, (index, _))| index - slot)
            .collect::<Vec<_>>();
        let mut slots = vec![Vec::new(); stored.len()];
        let mut lines = Vec::new();
        // Lines that only changed places among neighbours are each where the
        // user put them.
        let swapped = pairs.len() == stored.len()
            && pairs
                .iter()
                .zip(&ahead)
                .all(|(pair, ahead_here)| pair.is_some_and(|index| ahead[index] == *ahead_here));
        let in_order = !swapped && pairs.iter().flatten().is_sorted();
        let mut slot = None;
        for (at, (pair, line)) in pairs.into_iter().zip(&new.street).enumerate() {
            lines.push(match pair {
                Some(index) => {
                    let (origin, component) = stored[index].clone();
                    (origin, with_text(component, line))
                }
                None => (None, address_component("name", line)),
            });
            // A kept line stays where it stood, and a new one follows it.
            if swapped {
                slot = Some(at);
            } else if let Some(index) = pair.filter(|_| in_order) {
                slot = Some(index);
            }
            if let Some(slot) = slot {
                slots[slot].append(&mut lines);
            }
        }
        let first = components.iter().position(is_street);
        let last = components.iter().rposition(is_street);
        if !lines.is_empty() {
            // None of the lines says where it stands but among the others.
            unplaced = first.zip(last).map(|(first, last)| last - first + 1) != Some(stored.len());
            if let Some(slot) = slots.first_mut() {
                *slot = lines;
            } else {
                components.splice(0..0, lines);
            }
        }
        let mut slots = slots.into_iter();
        let mut edited = Vec::new();
        for (index, component) in components.into_iter().enumerate() {
            if first.is_some_and(|first| first <= index) && is_street(&component) {
                edited.extend(slots.next().unwrap_or_default());
            } else {
                edited.push(component);
            }
        }
        components = edited;
    }
    for ((kind, was), (_, text)) in scalars(old).into_iter().zip(scalars(new)) {
        if was == text {
            continue;
        }
        let is_kind = |component: &Value| component["kind"] == kind;
        match text {
            None => components.retain(|(_, component)| !is_kind(component)),
            Some(text) => {
                let shown = components
                    .iter_mut()
                    .map(|(_, component)| component)
                    .find(|component| is_kind(component) && component["value"].is_string());
                if let Some(component) = shown {
                    *component = with_text(component.take(), text);
                } else {
                    components.push((None, address_component(kind, text)));
                    unplaced = true;
                }
            }
        }
    }
    if components.is_empty() {
        for member in ["components", "isOrdered", "defaultSeparator"] {
            set(entry, member, None);
        }
        return;
    }
    // An address in no order has no separators (RFC 9553 section 2.5.1.1).
    let components = if unplaced {
        set(entry, "isOrdered", Some(json!(false)));
        set(entry, "defaultSeparator", None);
        components
            .into_iter()
            .map(|(_, component)| component)
            .collect()
    } else {
        separated(components, &gaps)
    };
    set(entry, "components", Some(Value::Array(components)));
}

fn with_text(mut component: Value, text: &str) -> Value {
    if component["value"] != text {
        set(&mut component, "value", Some(json!(text)));
        set(&mut component, "phonetic", None);
        // The reader shows a component without the kind RFC 9553 requires, and
        // a server can refuse one that is written.
        if !component["kind"].is_string() {
            set(&mut component, "kind", Some(json!("name")));
        }
    }
    component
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
            if T::LIST == ContactAddress::LIST {
                if !has_place(&entries[key]) {
                    entries.remove(key);
                    continue;
                }
                if entries[key] != before {
                    respelled.push(key.clone());
                }
            }
            (key.clone(), *rank)
        } else {
            let value = row.value();
            // Cleared, and gone from the card already.
            if T::LIST == ContactAddress::LIST && !has_place(&value) {
                continue;
            }
            let key = unused(T::PREFIX, |key| entries.contains_key(key));
            entries.insert(key.clone(), value);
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

pub(super) fn patch_addresses(
    out: &mut ContactCardPatch,
    card: &JmapContactCard,
    shown: Vec<Shown<ContactAddress>>,
    new: &[ContactAddress],
) {
    let new = new.iter().map(settled).collect::<Vec<_>>();
    patch_list(out, card, shown, &new);
}

pub(super) enum Field {
    Photo,
    Note,
}

impl Field {
    fn member(&self) -> &'static str {
        match self {
            Self::Photo => "uri",
            Self::Note => "note",
        }
    }

    fn shown<'a>(&self, entries: Option<&'a Entries>) -> Option<(&'a str, &'a str)> {
        entries?.iter().find_map(|(id, value)| {
            if matches!(self, Self::Photo) && value.get("kind")?.as_str()? != "photo" {
                return None;
            }
            Some((id.as_str(), value.get(self.member())?.as_str()?))
        })
    }

    pub(super) fn read(&self, entries: Option<&Entries>) -> Option<String> {
        self.shown(entries).map(|(_, text)| text.to_owned())
    }

    pub(super) fn patch(
        &self,
        out: &mut ContactCardPatch,
        card: &JmapContactCard,
        new: Option<&str>,
    ) {
        let (key, prefix) = match self {
            Self::Photo => ("media", "photo"),
            Self::Note => ("notes", "n"),
        };
        let stored = card.property(key).and_then(Value::as_object);
        let shown = self.shown(stored);
        if shown.map(|(_, text)| text) == new {
            return;
        }
        let mut entries = stored.cloned().unwrap_or_default();
        match (shown, new) {
            (Some((id, _)), Some(text)) => entries[id][self.member()] = json!(text),
            (Some((id, _)), None) => {
                entries.remove(id);
            }
            (None, Some(text)) => {
                let id = fresh(prefix, |id| entries.contains_key(id));
                let value = match self {
                    Self::Photo => photo_media_object(text),
                    Self::Note => json!({"@type":"Note","note":text}),
                };
                entries.insert(id, value);
            }
            (None, None) => return,
        }
        write_changes(out, card, key, entries, &[]);
    }
}

struct Row<'a> {
    id: &'a str,
    title_id: Option<&'a str>,
    shown: ContactOrganization,
}

/// Whether an Outlook user would call it a job title. A role is an assignment,
/// such as leading a project (RFC 9553 section 2.2.5), and shown as the job
/// title it would be overwritten by the next edit of that. Like any title the
/// form doesn't show, it stays on the card.
fn is_job_title(title: &Value) -> bool {
    title.get("kind").is_none_or(|kind| kind == "title")
}

fn rows<'a>(
    owner: Owner<'a>,
    organizations: Option<&'a Entries>,
    titles: Option<&'a Entries>,
) -> impl Iterator<Item = Row<'a>> {
    organizations
        .into_iter()
        .flatten()
        .filter_map(move |(id, value)| {
            let name = value.get("name")?.as_str()?.to_owned();
            let title = titles.into_iter().flatten().find_map(|(key, title)| {
                let shown = is_job_title(title) && title.get("organizationId")?.as_str()? == id;
                shown.then_some(())?;
                Some((key.as_str(), title.get("name")?.as_str()?))
            });
            Some(Row {
                id,
                title_id: title.map(|(key, _)| key),
                shown: ContactOrganization {
                    // A row is two entries. The title can change under it.
                    id: Some(
                        owner
                            .entry("organizations", id)
                            .observing(&[title.map_or("", |(key, _)| key)]),
                    ),
                    name,
                    title: title.map(|(_, name)| name.to_owned()),
                },
            })
        })
}

pub(super) fn organizations(
    owner: Owner<'_>,
    values: Option<&Entries>,
    titles: Option<&Entries>,
) -> Vec<ContactOrganization> {
    rows(owner, values, titles).map(|row| row.shown).collect()
}

/// The title the user edited is no longer the one the card shows, so the edit
/// would change one they never saw, or not show.
#[derive(Debug)]
pub(super) struct TitleGone;

pub(super) fn patch_organizations(
    out: &mut ContactCardPatch,
    owner: Owner<'_>,
    card: &JmapContactCard,
    new: &[ContactOrganization],
) -> Result<(), TitleGone> {
    let stored = card.organizations();
    let titles = card.property("titles").and_then(Value::as_object);
    let old: Vec<_> = rows(owner, stored, titles).collect();
    let shown = old.iter().map(|row| row.shown.clone()).collect::<Vec<_>>();
    if unchanged(&shown, new, false) {
        return Ok(());
    }
    let pairs = pair(&shown, new);
    let mut orgs = stored.cloned().unwrap_or_default();
    let mut jobs = titles.cloned().unwrap_or_default();
    for (org, pair) in new.iter().zip(&pairs) {
        let (id, title_id) = if let Some(index) = *pair {
            let row = &old[index];
            if row.shown.name != org.name {
                set(&mut orgs[row.id], "name", Some(json!(org.name)));
                // It files the organization under the old name.
                set(&mut orgs[row.id], "sortAs", None);
            }
            if row.shown.title == org.title {
                continue;
            }
            let observed = org
                .id
                .as_ref()
                .and_then(|id| id.observed(0, &[row.title_id.unwrap_or_default()]));
            if observed != Some(true) {
                if org.title.is_some() {
                    return Err(TitleGone);
                }
                // The title the user cleared is gone already.
                continue;
            }
            (row.id.to_owned(), row.title_id)
        } else {
            // An orphaned link must not attach itself to a new employer.
            let id = unused("o", |id| {
                orgs.contains_key(id)
                    || jobs
                        .values()
                        .any(|job| job.get("organizationId").and_then(Value::as_str) == Some(id))
            });
            orgs.insert(id.clone(), json!({"@type":"Organization","name":org.name}));
            (id, None)
        };
        match (title_id, &org.title) {
            (Some(key), Some(name)) => set(&mut jobs[key], "name", Some(json!(name))),
            (Some(key), None) => {
                jobs.remove(key);
            }
            (None, Some(name)) => {
                let key = unused("t", |key| jobs.contains_key(key));
                jobs.insert(
                    key,
                    json!({"@type":"Title","kind":"title","name":name,"organizationId":id}),
                );
            }
            (None, None) => {}
        }
    }
    let removed = (0..old.len()).filter(|index| !pairs.contains(&Some(*index)));
    for row in removed.map(|index| &old[index]) {
        orgs.remove(row.id);
        if let Some(key) = row.title_id {
            jobs.remove(key);
        }
        // Removing an employer removes its displayed title. The others
        // were never offered for deletion and can stand without a link.
        for job in jobs.values_mut().filter_map(Value::as_object_mut) {
            if job.get("organizationId").and_then(Value::as_str) == Some(row.id) {
                job.remove("organizationId");
            }
        }
    }
    write_changes(out, card, "organizations", orgs, &[]);
    write_changes(out, card, "titles", jobs, &[]);
    Ok(())
}

/// `respelled` are the entries whose every translation is stale.
fn write_changes(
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
mod tests {
    use super::super::{contact_from_jmap, jmap_patch_from_contact_patch};
    use super::*;
    use bifrost_types::{ContactCard, ContactPatch};

    fn patched(
        read: &Value,
        stored: &Value,
        change: impl Fn(&mut ContactCard),
    ) -> Result<Value, TitleGone> {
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
                "a": {"components": components, "isOrdered": true, "defaultSeparator": ", ",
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
        let near = json!({"addresses": {"a": {"isOrdered": true, "components": [
            part("number", "12"), part("name", "Main"), part("locality", "Oslo"),
            part("apartment", "4")]}}});
        let out = edit(&near, |card| card.addresses[0].street.swap(0, 1));
        assert_eq!(
            out["addresses"]["a"],
            json!({"isOrdered": true, "components": [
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
                "t2": {"name": "Hidden", "organizationId": "o"}}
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
    fn a_title_another_client_replaced_is_not_overwritten() {
        let read = json!({
            "organizations": {"o": {"name": "Acme", "sortAs": "acme"}},
            "titles": {"t1": {"name": "Clerk", "organizationId": "o"}}
        });
        let mut stored = read.clone();
        stored["titles"] = json!({"t2": {"name": "Manager", "organizationId": "o"}});
        assert!(
            patched(&read, &stored, |card| {
                card.organizations[0].title = Some("Head clerk".into());
            })
            .is_err()
        );
        assert_eq!(
            patched(&read, &stored, |card| {
                card.organizations[0].name = "Globex".into();
                card.organizations[0].title = None;
            })
            .expect("patch"),
            json!({"organizations": {"o": {"name": "Globex"}}})
        );
    }

    #[test]
    fn a_separator_stays_only_between_the_parts_it_was_written_for() {
        let part = |kind: &str, value: &str| json!({"kind": kind, "value": value});
        let gap = |value: &str| part("separator", value);
        let new = |value: &str| address_component("name", value);
        let [block, number, district, city, post] = [
            part("block", "2-7"),
            part("number", "2"),
            part("district", "Marunouchi"),
            part("locality", "Tokyo"),
            part("postcode", "100"),
        ];
        let stored = json!({"addresses": {"a": {"isOrdered": true, "defaultSeparator": ", ",
            "components": [gap("<"), block, gap("-"), number, gap(" "), district, city, gap(" "),
                post, gap(">")]}}});
        let street = |lines: &[&str]| lines.iter().map(ToString::to_string).collect::<Vec<_>>();
        let write = |change: &dyn Fn(&mut ContactAddress)| {
            edit(&stored, |card| change(&mut card.addresses[0]))["addresses"]["a"].clone()
        };
        let lines = |lines: &[&str]| write(&|address| address.street = street(lines));
        for (written, expected) in [
            // Corrected.
            (
                lines(&["2-7", "2", "Otemachi"]),
                json!([
                    gap("<"),
                    block,
                    gap("-"),
                    number,
                    gap(" "),
                    part("district", "Otemachi"),
                    city,
                    gap(" "),
                    post,
                    gap(">")
                ]),
            ),
            // Removed, one and two in a row, at an end and within.
            (
                lines(&["2-7", "Marunouchi"]),
                json!([gap("<"), block, district, city, gap(" "), post, gap(">")]),
            ),
            (
                lines(&["2-7"]),
                json!([gap("<"), block, city, gap(" "), post, gap(">")]),
            ),
            (
                lines(&["2", "Marunouchi"]),
                json!([number, gap(" "), district, city, gap(" "), post, gap(">")]),
            ),
            (
                write(&|address| address.postal_code = None),
                json!([gap("<"), block, gap("-"), number, gap(" "), district, city]),
            ),
            // Swapped. A space fits either way around, a hyphen does not, nor
            // does either beside another part.
            (
                lines(&["2-7", "Marunouchi", "2"]),
                json!([
                    gap("<"),
                    block,
                    district,
                    gap(" "),
                    number,
                    city,
                    gap(" "),
                    post,
                    gap(">")
                ]),
            ),
            (
                lines(&["2", "2-7", "Marunouchi"]),
                json!([number, block, district, city, gap(" "), post, gap(">")]),
            ),
            // Added.
            (
                lines(&["2-7", "Hut", "2", "Marunouchi"]),
                json!([
                    gap("<"),
                    block,
                    new("Hut"),
                    number,
                    gap(" "),
                    district,
                    city,
                    gap(" "),
                    post,
                    gap(">")
                ]),
            ),
            // Written anew.
            (
                lines(&["Main"]),
                json!([new("Main"), city, gap(" "), post, gap(">")]),
            ),
        ] {
            assert_eq!(written["components"], expected);
            assert_eq!(written["isOrdered"], json!(true));
            assert_eq!(written["defaultSeparator"], json!(", "));
        }
        // An empty one is blank too, and several in a row stay together.
        let run = json!({"addresses": {"a": {"isOrdered": true, "components":
            [number, gap("\n"), gap(""), district]}}});
        assert_eq!(
            edit(&run, |card| card.addresses[0].street.reverse())["addresses"]["a"]["components"],
            json!([district, gap("\n"), gap(""), number])
        );
        // Without an order there are no separators.
        let placeless = write(&|address| address.country = Some("Japan".into()));
        assert_eq!(
            placeless,
            json!({"isOrdered": false, "components":
                [block, number, district, city, post, address_component("country", "Japan")]})
        );
        // With no part left they go too.
        let cleared = edit(&stored, |card| {
            let address = &mut card.addresses[0];
            address.street.clear();
            address.locality = None;
            address.postal_code = None;
        });
        assert_eq!(cleared, json!({"addresses": null}));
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
        // The title became a role since the read.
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
