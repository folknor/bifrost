//! Edit the same entries that the shared card showed. Keep their wire ids
//! because other entries, including translations, can refer to them.

use super::{ContactCardPatch, ContactOrganization, JmapContactCard, photo_media_object};
use crate::core::patch::PatchPath;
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
        write_changes(out, card, key, entries);
    }
}

struct Row<'a> {
    id: &'a str,
    title_id: Option<&'a str>,
    shown: ContactOrganization,
}

fn rows<'a>(
    organizations: Option<&'a Entries>,
    titles: Option<&'a Entries>,
) -> impl Iterator<Item = Row<'a>> {
    organizations
        .into_iter()
        .flatten()
        .filter_map(move |(id, value)| {
            let name = value.get("name")?.as_str()?.to_owned();
            let title = titles.into_iter().flatten().find_map(|(key, title)| {
                (title.get("organizationId")?.as_str()? == id).then_some(())?;
                Some((key.as_str(), title.get("name")?.as_str()?))
            });
            Some(Row {
                id,
                title_id: title.map(|(key, _)| key),
                shown: ContactOrganization {
                    name,
                    title: title.map(|(_, name)| name.to_owned()),
                },
            })
        })
}

pub(super) fn organizations(
    values: Option<&Entries>,
    titles: Option<&Entries>,
) -> Vec<ContactOrganization> {
    rows(values, titles).map(|row| row.shown).collect()
}

pub(super) fn patch_organizations(
    out: &mut ContactCardPatch,
    card: &JmapContactCard,
    new: &[ContactOrganization],
) {
    let stored = card.organizations();
    let titles = card.property("titles").and_then(Value::as_object);
    let mut old: Vec<_> = rows(stored, titles).collect();
    if old.iter().map(|row| &row.shown).eq(new) {
        return;
    }
    // The form has no ids. Reserve unchanged rows before matching a title
    // edit or a rename, so removing a row never shifts the next one's data
    // onto it. Pair remaining replacements in display order.
    let mut matches: Vec<_> = new.iter().map(|org| (org, None)).collect();
    type Same = fn(&ContactOrganization, &ContactOrganization) -> bool;
    let rules: [Same; 4] = [
        |a, b| a == b,
        |a, b| a.name == b.name,
        |a, b| a.title.is_some() && a.title == b.title,
        |_, _| true,
    ];
    for same in rules {
        for (org, row) in &mut matches {
            if row.is_none()
                && let Some(index) = old.iter().position(|entry| same(org, &entry.shown))
            {
                *row = Some(old.remove(index));
            }
        }
    }
    let mut orgs = stored.cloned().unwrap_or_default();
    let mut jobs = titles.cloned().unwrap_or_default();
    for (org, row) in matches {
        let (id, title_id) = if let Some(row) = row {
            orgs[row.id]["name"] = json!(org.name);
            (row.id.to_owned(), row.title_id)
        } else {
            // An orphaned link must not attach itself to a new employer.
            let id = fresh("o", |id| {
                orgs.contains_key(id)
                    || jobs
                        .values()
                        .any(|job| job.get("organizationId").and_then(Value::as_str) == Some(id))
            });
            orgs.insert(id.clone(), json!({"@type":"Organization","name":org.name}));
            (id, None)
        };
        match (title_id, &org.title) {
            (Some(key), Some(name)) => jobs[key]["name"] = json!(name),
            (Some(key), None) => {
                jobs.remove(key);
            }
            (None, Some(name)) => {
                let key = fresh("t", |key| {
                    jobs.contains_key(key) || titles.is_some_and(|map| map.contains_key(key))
                });
                jobs.insert(
                    key,
                    json!({"@type":"Title","kind":"title","name":name,"organizationId":id}),
                );
            }
            (None, None) => {}
        }
    }
    for row in old {
        orgs.remove(row.id);
        if let Some(key) = row.title_id {
            jobs.remove(key);
        }
        // Removing an employer removes its displayed title. Other roles
        // were never offered for deletion and can stand without a link.
        for job in jobs.values_mut().filter_map(Value::as_object_mut) {
            if job.get("organizationId").and_then(Value::as_str) == Some(row.id) {
                job.remove("organizationId");
            }
        }
    }
    write_changes(out, card, "organizations", orgs);
    write_changes(out, card, "titles", jobs);
}

fn write_changes(out: &mut ContactCardPatch, card: &JmapContactCard, key: &str, entries: Entries) {
    let stored = card.property(key).and_then(Value::as_object);
    if stored.map_or(entries.is_empty(), |old| old == &entries) {
        return;
    }
    let new = if entries.is_empty() {
        Value::Null
    } else {
        Value::Object(entries)
    };
    // A translation of an edited member is stale, and a path into a removed
    // entry can invalidate the card. Compose with any earlier rename.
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
            !suffix.starts_with('/')
                || card.property(key).and_then(|old| old.pointer(suffix)) == new.pointer(suffix)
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
