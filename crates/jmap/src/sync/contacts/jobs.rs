//! The organizations and job titles of a JSContact card as one list of jobs,
//! and what a submitted list does to them.
//!
//! A card keeps the two apart. A `Title` names its `Organization` or none (RFC
//! 9553 section 2.2.5), and several can name one. To an Outlook user each
//! title is a job at a company, so a row is a job title with the company it
//! names, or a company without a job title.

use bifrost_types::ContactOrganization;
use bifrost_types::contact::entries::{ContactEntryId, pair, pair_lines, unchanged};
use serde_json::{Map, Value, json};

use super::merge::{Entries, set, unused, write_changes};
use super::{ContactCardPatch, EntryGone, JmapContactCard, Owner};

const LINK: &str = "organizationId";

struct Row<'a> {
    /// The key of the job title.
    title: Option<&'a str>,
    /// The key of the organization.
    organization: Option<&'a str>,
    shown: ContactOrganization,
}

/// Whether an Outlook user would call it a job title. A role is an assignment,
/// such as leading a project (RFC 9553 section 2.2.5), and shown as the job
/// title it would be overwritten by the next edit of that. It stays on the
/// card.
fn is_job_title(title: &Value) -> bool {
    title.get("kind").is_none_or(|kind| kind == "title")
}

fn filled(value: Option<&Value>) -> Option<&str> {
    value?.as_str().filter(|text| !text.is_empty())
}

fn units(organization: &Value) -> &[Value] {
    organization
        .get("units")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn unit_names(organization: &Value) -> Vec<String> {
    without_empty_end(
        units(organization)
            .iter()
            .filter_map(|unit| unit.get("name")?.as_str().map(str::to_owned))
            .collect(),
    )
}

/// The units without the empty ones after the last, as on CardDAV: a form sends
/// an empty text for a department left blank, and a user expects no blank
/// department to show. One ahead of another says which level that one is.
fn without_empty_end(mut units: Vec<String>) -> Vec<String> {
    while units.last().is_some_and(String::is_empty) {
        units.pop();
    }
    units
}

// A department change can separate two jobs at the same company. Compare
// the full path, since a literal semicolon is ordinary text in either field.
type Employer<'a> = (&'a str, &'a [String]);

fn employer(row: &ContactOrganization) -> Employer<'_> {
    (&row.company, &row.units)
}

fn present(row: &ContactOrganization) -> bool {
    !row.company.is_empty() || !row.units.is_empty()
}

fn observed<'a>(company: &'a str, units: &'a [String]) -> Vec<&'a str> {
    std::iter::once(company)
        .chain(units.iter().map(String::as_str))
        .collect()
}

fn as_read(id: &ContactEntryId, row: &ContactOrganization) -> bool {
    id.observed(1, &observed(&row.company, &row.units)) == Some(true)
}

fn rename(organization: &mut Value, (company, names): Employer<'_>) {
    if filled(organization.get("name")).unwrap_or_default() != company {
        set(
            organization,
            "name",
            (!company.is_empty()).then(|| json!(company)),
        );
        set(organization, "sortAs", None);
    }
    let old = unit_names(organization);
    if old == names {
        return;
    }
    if company.is_empty() {
        // With no company, the units are the only filing text.
        set(organization, "name", None);
        set(organization, "sortAs", None);
    }
    // Keep a unit's own metadata when it moves or its spelling changes.
    let (mut shown, hidden): (Vec<&Value>, Vec<&Value>) = units(organization)
        .iter()
        .partition(|unit| unit.get("name").and_then(Value::as_str).is_some());
    let blank = shown.split_off(old.len());
    let mut edited = Vec::new();
    for (name, at) in names.iter().zip(pair_lines(&old, names)) {
        let mut unit = at.map_or_else(|| json!({"@type":"OrgUnit"}), |i| shown[i].clone());
        if unit["name"] != *name {
            set(&mut unit, "name", Some(json!(name)));
            set(&mut unit, "sortAs", None);
        }
        edited.push(unit);
    }
    edited.extend(blank.into_iter().chain(hidden).cloned());
    set(
        organization,
        "units",
        (!edited.is_empty()).then_some(Value::Array(edited)),
    );
}

fn rows<'a>(
    owner: Owner<'_>,
    organizations: Option<&'a Entries>,
    titles: Option<&'a Entries>,
) -> Vec<Row<'a>> {
    let titled = |key: &'a str, name: &str, organization: Option<(&'a str, &str, &[String])>| {
        let (at, company, units) = organization.unwrap_or_default();
        Row {
            title: Some(key),
            organization: organization.map(|(key, ..)| key),
            shown: ContactOrganization {
                // The company can change under the title.
                id: Some(
                    owner
                        .entry("titles", key)
                        .observing(&[at])
                        .observing(&observed(company, units)),
                ),
                company: company.to_string(),
                units: units.to_vec(),
                title: Some(name.to_string()),
            },
        }
    };
    let titles = titles
        .into_iter()
        .flatten()
        .filter(|(_, title)| is_job_title(title))
        .filter_map(|(key, title)| {
            let link = title.get(LINK).and_then(Value::as_str);
            Some((key.as_str(), filled(title.get("name"))?, link))
        })
        .collect::<Vec<_>>();
    let mut rows = Vec::new();
    let organizations = || {
        organizations
            .into_iter()
            .flatten()
            .filter(|(_, organization)| organization.is_object())
    };
    for (at, organization) in organizations() {
        let company = filled(organization.get("name"))
            .unwrap_or_default()
            .to_owned();
        let units = unit_names(organization);
        let before = rows.len();
        for (key, name, link) in &titles {
            if *link == Some(at) {
                rows.push(titled(key, name, Some((at, &company, &units))));
            }
        }
        if rows.len() == before && (!company.is_empty() || !units.is_empty()) {
            rows.push(Row {
                title: None,
                organization: Some(at),
                shown: ContactOrganization {
                    id: Some(owner.entry("organizations", at)),
                    units,
                    company,
                    title: None,
                },
            });
        }
    }
    for (key, name, link) in titles {
        if !organizations().any(|(at, _)| Some(at.as_str()) == link) {
            rows.push(titled(key, name, None));
        }
    }
    rows
}

pub(super) fn read(
    owner: Owner<'_>,
    organizations: Option<&Entries>,
    titles: Option<&Entries>,
) -> Vec<ContactOrganization> {
    rows(owner, organizations, titles)
        .into_iter()
        .map(|row| row.shown)
        .collect()
}

/// The rows that say something. A form sends an empty text for a field left
/// blank, and a row it emptied is a removed one.
fn submitted(rows: &[ContactOrganization]) -> Vec<ContactOrganization> {
    rows.iter()
        .map(|row| ContactOrganization {
            units: without_empty_end(row.units.clone()),
            title: row.title.clone().filter(|title| !title.is_empty()),
            ..row.clone()
        })
        .filter(|row| present(row) || row.title.is_some())
        .collect()
}

fn new_organization(fields: Employer<'_>, source: Option<&Value>) -> Value {
    // A split creates another company, but the department still
    // carries its own sorting and extension fields. Seed only the units.
    let mut organization = json!({"@type":"Organization"});
    if let Some(source) = source {
        let visible = units(source)
            .iter()
            .filter(|unit| unit.get("name").and_then(Value::as_str).is_some())
            .cloned()
            .collect::<Vec<_>>();
        if !visible.is_empty() {
            organization["units"] = Value::Array(visible);
        }
    }
    rename(&mut organization, fields);
    organization
}

fn new_title(name: &str, organization: Option<&str>) -> Value {
    let mut title = json!({"@type": "Title", "kind": "title", "name": name});
    if let Some(organization) = organization {
        title[LINK] = json!(organization);
    }
    title
}

/// The `organizations` and `titles` of a new card.
pub(super) fn create(rows: &[ContactOrganization]) -> (Entries, Entries) {
    let (mut organizations, mut titles) = (Map::new(), Map::new());
    for (index, row) in submitted(rows).iter().enumerate() {
        let key = present(row).then(|| format!("o{index}"));
        if let Some(key) = &key {
            organizations.insert(key.clone(), new_organization(employer(row), None));
        }
        if let Some(title) = &row.title {
            titles.insert(format!("t{index}"), new_title(title, key.as_deref()));
        }
    }
    (organizations, titles)
}

/// What a submitted row is about.
#[derive(Clone, Copy)]
enum Standing<'a> {
    /// The stored row with this index.
    Stored(usize),
    /// A title that is cleared already, and the organization it was at.
    Done(Option<&'a str>),
    New,
}

/// Whether two titles were read at the same organization.
fn same_origin(a: &ContactEntryId, b: &ContactEntryId) -> bool {
    let origin = |id: &ContactEntryId| id.as_str().split('-').nth(1).map(str::to_string);
    a.observed(0, &[""]) == Some(false) && origin(a) == origin(b)
}

/// Find what each row of `new` is about. A row can change between a title and
/// a company alone, and then its id names an entry that is gone or shows no row
/// of its own. The organization, which the id names too, tells where it went.
fn standings<'a>(
    owner: Owner<'_>,
    organizations: &'a Entries,
    old: &[Row<'_>],
    new: &[ContactOrganization],
) -> Result<Vec<Standing<'a>>, EntryGone> {
    let known = |id: &ContactEntryId| {
        organizations.keys().map(String::as_str).find(|key| {
            owner.entry("organizations", key).same_entry(id) || id.observed(0, &[key]) == Some(true)
        })
    };
    let names = |id: &ContactEntryId, row: &Row<'_>| {
        row.shown.id.as_ref().is_some_and(|own| own.same_entry(id))
    };
    let named = |row: &Row<'_>| {
        new.iter()
            .filter_map(|new| new.id.as_ref())
            .any(|id| names(id, row))
    };
    // The company the row asks for is the one its title was at.
    let stays = |id: &ContactEntryId, row: &ContactOrganization, at: &str| {
        as_read(id, row)
            || (filled(organizations[at].get("name")).unwrap_or_default() == row.company
                && unit_names(&organizations[at]) == row.units)
    };
    let mut resolved = new.to_vec();
    let mut cleared = vec![false; new.len()];
    for (at, row) in new.iter().enumerate() {
        let Some(id) = &row.id else { continue };
        if old.iter().any(|old| names(id, old)) {
            continue;
        }
        if id.observed(0, &[""]).is_some() {
            if row.title.is_none() {
                cleared[at] = true;
                // An equal company elsewhere is not the one it was at.
                resolved[at].id = None;
            }
        } else if let Some(organization) = known(id)
            && let Some(titled) = old.iter().find(|old| {
                old.organization == Some(organization)
                    && employer(&old.shown) == employer(row)
                    && old.shown.title == row.title
                    && !named(old)
            })
        {
            // The company alone got this title.
            resolved[at].id.clone_from(&titled.shown.id);
        }
    }
    let shown = old.iter().map(|row| row.shown.clone()).collect::<Vec<_>>();
    let mut pairs = pair(&shown, &resolved);
    let mut standings = Vec::new();
    for (at, row) in new.iter().enumerate() {
        let free = |index: &usize| !pairs.contains(&Some(*index));
        let standing = match (pairs[at], &row.id) {
            (Some(index), _) => Standing::Stored(index),
            (None, None) => Standing::New,
            (None, Some(id)) => {
                let organization = known(id);
                let mut bare = (0..old.len()).filter(free).filter(|index| {
                    old[*index].title.is_none() && employer(&shown[*index]) == employer(row)
                });
                // Another row from there went to the same new company.
                let joined = || {
                    new.iter().zip(&pairs).any(|(other, pair)| {
                        employer(other) == employer(row)
                            && other.id.as_ref().is_some_and(|id_| same_origin(id, id_))
                            && pair.is_some_and(|index| employer(&shown[index]) == employer(row))
                    })
                };
                if !cleared[at] {
                    // A copy of a row that is there is a new one.
                    if organization.is_some() && !old.iter().any(|old| names(id, old)) {
                        return Err(EntryGone::Title);
                    }
                    Standing::New
                } else if let Some(organization) = organization.filter(|at| stays(id, row, at)) {
                    let replaced = (0..old.len()).filter(free).any(|index| {
                        old[index].title.is_some() && old[index].organization == Some(organization)
                    });
                    if replaced {
                        return Err(EntryGone::Title);
                    }
                    Standing::Done(Some(organization))
                } else if joined() {
                    Standing::Done(None)
                } else if let (Some(index), None) = (bare.next(), bare.next()) {
                    Standing::Stored(index)
                } else if organization.is_some() {
                    return Err(EntryGone::Title);
                } else {
                    Standing::New
                }
            }
        };
        if let Standing::Stored(index) = standing {
            pairs[at] = Some(index);
        }
        standings.push(standing);
    }
    Ok(standings)
}

/// Write the submitted jobs onto the stored ones.
pub(super) fn patch(
    out: &mut ContactCardPatch,
    owner: Owner<'_>,
    card: &JmapContactCard,
    new: &[ContactOrganization],
) -> Result<(), EntryGone> {
    let stored = card.organizations().cloned().unwrap_or_default();
    let titles = card.property("titles").and_then(Value::as_object);
    let old = rows(owner, Some(&stored), titles);
    let new = submitted(new);
    let shown = old.iter().map(|row| row.shown.clone()).collect::<Vec<_>>();
    if unchanged(&shown, &new, false) {
        return Ok(());
    }
    let standings = standings(owner, &stored, &old, &new)?;
    let mut organizations = stored.clone();
    let mut jobs = titles.cloned().unwrap_or_default();

    // The organization each row stands on, and whether the row leaves it be. A
    // company sent back as read is no edit, also where another client moved
    // the title since.
    let origins = new
        .iter()
        .zip(&standings)
        .map(|(row, standing)| match standing {
            Standing::Stored(index) => {
                let old = &old[*index];
                let read = row.id.as_ref().is_some_and(|id| as_read(id, row));
                (
                    old.organization,
                    employer(&old.shown) == employer(row) || read,
                )
            }
            Standing::Done(organization) => (*organization, true),
            Standing::New => (None, false),
        })
        .collect::<Vec<_>>();
    let mut targets = origins
        .iter()
        .map(|(origin, kept)| origin.filter(|_| *kept).map(str::to_string))
        .collect::<Vec<_>>();
    // An orphaned link must not attach itself to a new employer.
    let linked = jobs
        .values()
        .filter_map(|job| job.get(LINK)?.as_str().map(str::to_string))
        .collect::<Vec<_>>();
    let add = |organizations: &mut Entries, name: Employer<'_>, source: Option<&Value>| {
        let key = unused("o", |key| {
            organizations.contains_key(key) || linked.iter().any(|link| link == key)
        });
        organizations.insert(key.clone(), new_organization(name, source));
        key
    };

    let mut seen = Vec::new();
    for (index, row) in old.iter().enumerate() {
        let Some(at) = row.organization.filter(|at| !seen.contains(at)) else {
            continue;
        };
        seen.push(at);
        let members = (0..new.len())
            .filter(|member| origins[*member].0 == Some(at))
            .collect::<Vec<_>>();
        // Another client moved the title away, so the user never saw the
        // company alone.
        let left = row.title.is_none()
            && !standings
                .iter()
                .any(|standing| matches!(standing, Standing::Stored(stored) if *stored == index))
            && new
                .iter()
                .filter_map(|row| row.id.as_ref())
                .any(|id| id.observed(0, &[at]) == Some(true));
        let stays = left || members.iter().any(|member| origins[*member].1);
        let mut names = members
            .iter()
            .filter(|member| !origins[**member].1 && present(&new[**member]))
            .map(|member| employer(&new[*member]))
            .collect::<Vec<_>>();
        names.sort_unstable();
        names.dedup();
        // An Outlook user may hold two jobs in different divisions of
        // one company. Keep the shared organization only while the jobs
        // agree on both the company and the complete unit path.
        let renamed = !stays && names.len() == 1;
        for name in names {
            let key = if renamed {
                rename(&mut organizations[at], name);
                at.to_string()
            } else {
                add(&mut organizations, name, Some(&stored[at]))
            };
            for member in &members {
                if !origins[*member].1 && employer(&new[*member]) == name {
                    targets[*member] = Some(key.clone());
                }
            }
        }
        if !stays && !renamed {
            organizations.remove(at);
        }
    }
    for (member, row) in new.iter().enumerate() {
        if origins[member] == (None, false) && present(row) {
            targets[member] = Some(add(&mut organizations, employer(row), None));
        }
    }

    for (member, row) in new.iter().enumerate() {
        let target = targets[member].as_deref();
        let stored = match standings[member] {
            Standing::Stored(index) => old[index].title,
            _ => None,
        };
        match (stored, &row.title) {
            (Some(key), Some(title)) => {
                if jobs[key]["name"] != *title {
                    set(&mut jobs[key], "name", Some(json!(title)));
                }
                if !origins[member].1 {
                    set(&mut jobs[key], LINK, target.map(|target| json!(target)));
                }
            }
            (Some(key), None) => {
                jobs.remove(key);
            }
            (None, Some(title)) => {
                let key = unused("t", |key| jobs.contains_key(key));
                jobs.insert(key, new_title(title, target));
            }
            (None, None) => {}
        }
    }
    for (index, row) in old.iter().enumerate() {
        let kept = standings
            .iter()
            .any(|standing| matches!(standing, Standing::Stored(stored) if *stored == index));
        if let Some(key) = row.title.filter(|_| !kept) {
            jobs.remove(key);
        }
    }
    // A role was never offered for deletion, and can stand without a link.
    for job in jobs.values_mut() {
        let link = job.get(LINK).and_then(Value::as_str);
        if link.is_some_and(|at| stored.contains_key(at) && !organizations.contains_key(at)) {
            set(job, LINK, None);
        }
    }
    write_changes(out, card, "organizations", organizations, &[]);
    write_changes(out, card, "titles", jobs, &[]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::merge::tests::{patched, written};
    use super::super::{Owner, contact_from_jmap};
    use super::*;
    use crate::contact_card::ContactCard;

    type Job<'a> = (&'a str, &'a str);

    fn shown(card: &Value) -> Vec<ContactOrganization> {
        let mut card = card.clone();
        card["id"] = json!("c1");
        contact_from_jmap(
            "a",
            serde_json::from_value::<ContactCard>(card).expect("card"),
        )
        .organizations
    }

    fn jobs(rows: &[ContactOrganization]) -> Vec<Job<'_>> {
        let mut jobs = rows
            .iter()
            .map(|row| (row.company.as_str(), row.title.as_deref().unwrap_or("")))
            .collect::<Vec<_>>();
        jobs.sort_unstable();
        jobs
    }

    fn row(id: Option<ContactEntryId>, (name, title): Job<'_>) -> ContactOrganization {
        ContactOrganization {
            id,
            units: Vec::new(),
            company: name.into(),
            title: Some(title.into()),
        }
    }

    /// The title `key`, or the organization, with the company it names.
    fn job<'a>(card: &'a Value, title: &str) -> (&'a Value, &'a Value) {
        let title = card["titles"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(_, stored)| stored)
            .find(|stored| stored["name"] == title)
            .expect("title");
        let at = title[LINK].as_str().unwrap_or_default();
        (title, &card["organizations"][at])
    }

    fn reversed(rows: &[ContactOrganization]) -> Vec<ContactOrganization> {
        rows.iter().rev().cloned().collect()
    }

    /// Submit each job of `edits` in the place of the one named, in either
    /// order. The card then shows `after`, and the same update made again
    /// writes nothing.
    fn edited(stored: &Value, edits: &[(Job<'_>, Job<'_>)], after: &[Job<'_>]) -> Value {
        let read = shown(stored);
        let mut left = read.clone();
        let rows = edits
            .iter()
            .map(|(old, new)| {
                let at = left
                    .iter()
                    .position(|row| jobs(std::slice::from_ref(row)) == [*old])
                    .expect("a job shown");
                let original = left.remove(at);
                let mut changed = row(original.id, *new);
                if !changed.company.is_empty() {
                    changed.units = original.units;
                }
                changed
            })
            .collect::<Vec<_>>();
        let mut card = Value::Null;
        for rows in [reversed(&rows), rows] {
            let write = |onto: &Value| {
                patched(stored, onto, |card| card.organizations.clone_from(&rows)).expect("patch")
            };
            card = written(stored, &write(stored));
            assert_eq!(jobs(&shown(&card)), after, "{card}");
            assert_eq!(write(&card), json!({}), "again: {card}");
        }
        card
    }

    fn card() -> Value {
        json!({
            "organizations": {"o": {"name": "Acme", "sortAs": "acme", "units": [{"name": "Lab"}]}},
            "titles": {
                "t1": {"name": "Engineer", "organizationId": "o", "vendor": 1},
                "t2": {"name": "Director", "organizationId": "o"},
                "r": {"name": "Lead", "kind": "role", "organizationId": "o"}}
        })
    }

    const ENGINEER: Job<'_> = ("Acme", "Engineer");
    const DIRECTOR: Job<'_> = ("Acme", "Director");

    #[test]
    fn every_job_title_shows_with_its_company() {
        let card = json!({
            "organizations": {
                "a": {"name": "Acme", "units": [{"name": "Lab"}]},
                "b": {"units": [{"name": "Sales"}, {"name": "West"}]},
                "c": {"name": ""}, "d": {"name": ""}, "e": {"contexts": {"work": true}}, "f": 1},
            "titles": {
                "1": {"name": "Engineer", "organizationId": "a"},
                "2": {"name": "Director", "organizationId": "a"},
                "3": {"name": "Clerk"}, "4": {"name": "Buyer", "organizationId": "gone"},
                "5": {"name": "Cook", "organizationId": "c"},
                "6": {"name": "Guard", "organizationId": "f"},
                "7": {"name": "", "organizationId": "b"},
                "8": {"name": "Lead", "kind": "role"}, "9": "junk"}
        });
        assert_eq!(
            jobs(&shown(&card)),
            [
                ("", ""),
                ("", "Buyer"),
                ("", "Clerk"),
                ("", "Cook"),
                ("", "Guard"),
                DIRECTOR,
                ENGINEER,
            ]
        );
        assert_eq!(
            patched(&card, &card, |card| card.organizations.reverse()).expect("patch"),
            json!({})
        );
    }

    #[test]
    fn a_title_can_lose_and_gain_a_company() {
        // The company goes with all it holds, once no job names it.
        let alone = edited(
            &card(),
            &[(ENGINEER, ("", "Engineer")), (DIRECTOR, ("", "Director"))],
            &[("", "Director"), ("", "Engineer")],
        );
        assert_eq!(
            alone,
            json!({"titles": {
                "t1": {"name": "Engineer", "vendor": 1}, "t2": {"name": "Director"},
                "r": {"name": "Lead", "kind": "role"}}})
        );
        let kept = edited(
            &card(),
            &[(ENGINEER, ("", "Engineer")), (DIRECTOR, DIRECTOR)],
            &[("", "Engineer"), DIRECTOR],
        );
        assert_eq!(kept["organizations"], card()["organizations"]);
        let joined = edited(
            &alone,
            &[
                (("", "Engineer"), ("Globex", "Engineer")),
                (("", "Director"), ("", "Director")),
            ],
            &[("", "Director"), ("Globex", "Engineer")],
        );
        let (title, company) = job(&joined, "Engineer");
        assert_eq!(title["vendor"], json!(1));
        assert_eq!(*company, json!({"@type": "Organization", "name": "Globex"}));
        // Emptied in the form.
        edited(
            &alone,
            &[
                (("", "Engineer"), ("", "")),
                (("", "Director"), ("", "Director")),
            ],
            &[("", "Director")],
        );
        // A company typed into an organization that had none.
        let nameless = json!({"organizations": {"o": {"name": "", "vendor": 1}},
            "titles": {"t": {"name": "Clerk", "organizationId": "o"}}});
        let named = edited(
            &nameless,
            &[(("", "Clerk"), ("Acme", "Clerk"))],
            &[("Acme", "Clerk")],
        );
        assert_eq!(
            named["organizations"]["o"],
            json!({"name": "Acme", "vendor": 1})
        );
    }

    #[test]
    fn a_new_company_is_a_rename_where_every_job_has_it() {
        let renamed = edited(
            &card(),
            &[
                (ENGINEER, ("Globex", "Engineer")),
                (DIRECTOR, ("Globex", "Director")),
            ],
            &[("Globex", "Director"), ("Globex", "Engineer")],
        );
        assert_eq!(
            renamed["organizations"],
            json!({"o": {"name": "Globex", "units": [{"name": "Lab"}]}})
        );
        // One of the jobs changed companies.
        let split = edited(
            &card(),
            &[(ENGINEER, ("Globex", "Engineer")), (DIRECTOR, DIRECTOR)],
            &[DIRECTOR, ("Globex", "Engineer")],
        );
        assert_eq!(split["organizations"]["o"], card()["organizations"]["o"]);
        assert_eq!(split["titles"]["r"], card()["titles"]["r"]);
        // Both did, to different ones: neither takes the old one's details.
        let parted = edited(
            &card(),
            &[
                (ENGINEER, ("Globex", "Engineer")),
                (DIRECTOR, ("Initech", "Director")),
            ],
            &[("Globex", "Engineer"), ("Initech", "Director")],
        );
        assert_eq!(parted["organizations"].as_object().expect("two").len(), 2);
        assert_eq!(
            parted["titles"]["r"],
            json!({"name": "Lead", "kind": "role"})
        );
        // Two of three to one: they share it.
        let mut three = card();
        three["titles"]["t3"] = json!({"name": "Treasurer", "organizationId": "o"});
        let treasurer = ("Acme", "Treasurer");
        let shared = edited(
            &three,
            &[
                (ENGINEER, ENGINEER),
                (DIRECTOR, ("Globex", "Director")),
                (treasurer, ("Globex", "Treasurer")),
            ],
            &[ENGINEER, ("Globex", "Director"), ("Globex", "Treasurer")],
        );
        assert_eq!(shared["organizations"].as_object().expect("two").len(), 2);
        // Two titles cleared as their company changes leave one company.
        edited(
            &three,
            &[
                (ENGINEER, ("Globex", "")),
                (DIRECTOR, ("Globex", "")),
                (treasurer, ("Initech", "Treasurer")),
            ],
            &[("Globex", ""), ("Initech", "Treasurer")],
        );
        // A title cleared as its company changes joins the job that went along.
        edited(
            &three,
            &[
                (ENGINEER, ("Globex", "")),
                (DIRECTOR, ("Globex", "Director")),
                (treasurer, ("Initech", "Treasurer")),
            ],
            &[("Globex", "Director"), ("Initech", "Treasurer")],
        );
    }

    /// Both rows of a title copied in the form have its id.
    #[test]
    fn a_copied_job_is_a_new_one() {
        let stored = card();
        let patch = patched(&stored, &stored, |card| {
            let mut copy = card.organizations[0].clone();
            copy.title = Some("Buyer".into());
            card.organizations.push(copy);
        })
        .expect("no title moved");
        let after = written(&stored, &patch);
        assert_eq!(
            jobs(&shown(&after)),
            [("Acme", "Buyer"), DIRECTOR, ENGINEER]
        );
        assert_eq!(after["titles"]["t1"], stored["titles"]["t1"]);
    }

    #[test]
    fn a_cleared_title_leaves_the_company() {
        let one = edited(
            &card(),
            &[(ENGINEER, ("Acme", "")), (DIRECTOR, DIRECTOR)],
            &[DIRECTOR],
        );
        assert_eq!(one["organizations"], card()["organizations"]);
        let bare = edited(
            &card(),
            &[(ENGINEER, ("Acme", "")), (DIRECTOR, ("Acme", ""))],
            &[("Acme", "")],
        );
        assert_eq!(bare["organizations"], card()["organizations"]);
        assert_eq!(bare["titles"], json!({"r": card()["titles"]["r"]}));
        edited(
            &card(),
            &[(ENGINEER, ("Globex", "")), (DIRECTOR, DIRECTOR)],
            &[DIRECTOR, ("Globex", "")],
        );
        // The same title at two companies of one name.
        let twins = json!({"organizations": {
            "a": {"name": "Acme", "units": [{"name": "Lab"}]}, "b": {"name": "Acme"}}});
        let company = ("Acme", "");
        edited(
            &twins,
            &[(company, ENGINEER), (company, ENGINEER)],
            &[ENGINEER, ENGINEER],
        );
    }

    #[test]
    fn a_removed_job_leaves_the_others() {
        let left = edited(&card(), &[(DIRECTOR, DIRECTOR)], &[DIRECTOR]);
        assert_eq!(left["organizations"], card()["organizations"]);
        assert!(left["titles"].get("t1").is_none());
        let none = edited(&card(), &[], &[]);
        assert_eq!(
            none,
            json!({"titles": {"r": {"name": "Lead", "kind": "role"}}})
        );
    }

    #[test]
    fn an_organization_without_a_name_is_renamed_by_its_units() {
        let stored = json!({"organizations": {"o": {"name": "", "sortAs": "s", "units": [
            {"name": "Sales", "sortAs": "s1"}, {"name": "West", "sortAs": "w1"}]}}});
        let shown = shown(&stored);
        assert_eq!(shown[0].company, "");
        assert_eq!(shown[0].units, ["Sales", "West"]);
        let write = |company: &str, units: &[&str]| {
            let patch = patched(&stored, &stored, |card| {
                let row = &mut card.organizations[0];
                row.company = company.into();
                row.units = units.iter().copied().map(str::to_owned).collect();
            })
            .unwrap();
            written(&stored, &patch)["organizations"]["o"].clone()
        };
        assert_eq!(write("", &["Sales", "West"]), stored["organizations"]["o"]);
        let (organizations, _) = create(&shown);
        assert_eq!(
            organizations["o0"],
            json!({"@type":"Organization", "units":[
                {"@type":"OrgUnit","name":"Sales"},{"@type":"OrgUnit","name":"West"}
            ]})
        );
        assert_eq!(
            write("", &["Sales", "East"]),
            json!({"units":[{"name":"Sales","sortAs":"s1"},{"name":"East"}]})
        );
        assert_eq!(write("Acme", &[]), json!({"name":"Acme"}));
        assert_eq!(
            write("A;B", &["Sales", "West", "R;D"])["units"][2],
            json!({"@type":"OrgUnit","name":"R;D"})
        );
    }

    /// As on CardDAV: a stored blank unit at the end does not show and stays,
    /// and a form that leaves the department blank does not store one.
    #[test]
    fn an_empty_end_of_a_company_is_no_department() {
        let company = json!({"organizations": {"o": {"name": "Acme", "units": [
            {"name": ""}, {"name": "Lab"}, {"name": "", "vendor": 1}]}}});
        assert_eq!(shown(&company)[0].units, ["", "Lab"]);
        let unit = |name: &str| {
            let patch = patched(&company, &company, |card| {
                card.organizations[0].units = vec![String::new(), name.into(), String::new()];
            });
            patch.unwrap()
        };
        assert_eq!(unit("Lab"), json!({}));
        assert_eq!(
            written(&company, &unit("Ward"))["organizations"]["o"]["units"],
            json!([{"name": ""}, {"name": "Ward"}, {"name": "", "vendor": 1}])
        );

        let stored = json!({"organizations": {"o": {"units": [{"name": ""}]}}});
        assert!(shown(&stored).is_empty());
        let form = |title: &str| ContactOrganization {
            units: vec![String::new()],
            ..row(None, ("", title))
        };
        let (organizations, titles) = create(&[form(""), form("Clerk")]);
        assert!(organizations.is_empty());
        assert_eq!(titles.len(), 1);
        let patch = patched(&stored, &stored, |card| {
            card.organizations = vec![form("Clerk")];
        })
        .unwrap();
        assert!(patch.get("organizations").is_none());
        assert_eq!(patch["titles"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn split_keeps_the_units_members() {
        let mut stored = card();
        stored["organizations"]["o"]["units"][0] = json!({"name":"Lab","sortAs":"L","vendor":4});
        let split = edited(
            &stored,
            &[(ENGINEER, ("Globex", "Engineer")), (DIRECTOR, DIRECTOR)],
            &[DIRECTOR, ("Globex", "Engineer")],
        );
        assert_eq!(
            job(&split, "Engineer").1["units"],
            stored["organizations"]["o"]["units"]
        );
    }

    #[test]
    fn departments_distinguish_jobs_even_when_the_company_is_the_same() {
        let stored = card();
        let change = |card: &mut bifrost_types::ContactCard| {
            card.organizations[0].units = vec!["Sales;West".into()];
        };
        let patch = patched(&stored, &stored, change).unwrap();
        let after = written(&stored, &patch);
        assert_eq!(job(&after, "Director").1, &stored["organizations"]["o"]);
        assert_eq!(job(&after, "Engineer").1["units"][0]["name"], "Sales;West");
        assert_eq!(patched(&stored, &after, change).unwrap(), json!({}));
    }

    /// What another client did since the read is not undone, and no edit gets
    /// lost without a word.
    #[test]
    fn an_edit_of_a_job_that_changed_meanwhile() {
        let read = card();
        let submit = |onto: &Value, change: &dyn Fn(&mut Vec<ContactOrganization>)| {
            patched(&read, onto, |card| change(&mut card.organizations))
        };
        // Moved: the company sent back is no edit.
        let mut moved = read.clone();
        moved["organizations"]["p"] = json!({"name": "Globex"});
        moved["titles"]["t1"][LINK] = json!("p");
        let patch = submit(&moved, &|rows| rows[0].title = Some("Senior".into())).expect("patch");
        let after = written(&moved, &patch);
        assert_eq!(jobs(&shown(&after)), [DIRECTOR, ("Globex", "Senior")]);
        // Both moved, and the company the user never saw alone stays.
        moved["titles"]["t2"][LINK] = json!("p");
        let patch = submit(&moved, &|rows| rows[0].title = Some("Senior".into())).expect("patch");
        assert!(patch.get("organizations").is_none(), "{patch}");

        // Deleted: there is nothing to give the new title or company to.
        let mut deleted = read.clone();
        set(&mut deleted["titles"], "t1", None);
        for (name, title) in [("Acme", "Senior"), ("Globex", "")] {
            assert!(
                submit(&deleted, &|rows| {
                    rows[0].company = name.into();
                    rows[0].title = Some(title.into());
                })
                .is_err()
            );
        }
        assert_eq!(
            submit(&deleted, &|rows| rows[0].title = None).expect("patch"),
            json!({})
        );
        // An equal company, which the user removed, is not the one it was at.
        let mut twin = read.clone();
        twin["organizations"]["z"] = json!({"name": "Acme"});
        let mut without = twin.clone();
        set(&mut without["titles"], "t1", None);
        let patch = patched(&twin, &without, |card| {
            card.organizations.retain(|row| row.title.is_some());
            card.organizations[0].title = None;
        })
        .expect("patch");
        assert_eq!(
            patch,
            json!({"organizations": {"o": read["organizations"]["o"]}})
        );
        // Another title took its place.
        deleted["titles"]["t9"] = json!({"name": "Manager", "organizationId": "o"});
        assert!(submit(&deleted, &|rows| rows[0].title = None).is_err());
    }

    /// Consumers store ids, and the writer reads the observations in them.
    #[test]
    fn an_id_says_what_the_row_was() {
        let owner = Owner {
            account: "a",
            card: "c1",
        };
        let card = json!({"organizations": {"o": {"name": "Acme"}, "p": {"name": "Globex"}},
            "titles": {"t": {"name": "Engineer", "organizationId": "o"}, "u": {"name": "Clerk"}}});
        let ids = shown(&card)
            .into_iter()
            .map(|row| ContactEntryId::from(row.id.expect("id").as_str().to_string()))
            .collect::<Vec<_>>();
        let [titled, bare, alone] = <[_; 3]>::try_from(ids).expect("rows");
        assert!(titled.same_entry(&owner.entry("titles", "t")));
        assert_eq!(titled.observed(0, &["o"]), Some(true));
        assert_eq!(titled.observed(1, &["Acme"]), Some(true));
        assert!(bare.same_entry(&owner.entry("organizations", "p")));
        assert_eq!(bare.observed(0, &[""]), None);
        assert_eq!(alone.observed(0, &[""]), Some(true));
    }

    #[test]
    fn a_new_title_alone_has_no_organization() {
        let new = [
            row(None, ("", "Clerk")),
            row(None, ("", "")),
            row(None, ("Acme", "")),
        ];
        let (organizations, titles) = create(&new);
        assert_eq!(
            Value::Object(organizations),
            json!({"o1": {"@type": "Organization", "name": "Acme"}})
        );
        assert_eq!(
            Value::Object(titles),
            json!({"t0": {"@type": "Title", "kind": "title", "name": "Clerk"}})
        );
        let stored = json!({});
        let patch = patched(&stored, &stored, |card| {
            card.organizations.extend(new.iter().cloned());
        })
        .expect("patch");
        assert_eq!(
            jobs(&shown(&written(&stored, &patch))),
            [("", "Clerk"), ("Acme", "")]
        );
    }
}
