//! Reads the ORG and TITLE lines of a card as organizations, and writes a
//! submitted list of them onto those lines.
//!
//! A row is an ORG line with the TITLE that belongs to it. [`partners`] decides
//! which one does, for the reader and the writer both, and the writer reads its
//! own result back. Each of the two lines is kept or rewritten on its own: a
//! user who corrects a job title expects the company's label and language in
//! other clients to stay.

use std::collections::{HashMap, HashSet};

use bifrost_types::ContactOrganization;
use bifrost_types::contact::entries::{ContactEntry, EntryIds, Likeness, pair, unchanged};

use super::component::{Component, append as append_components, components};
use super::entries::{ENCODING, Head, ListEdit, is_derived, rewrite_text};
use super::{
    ContentLine, LineGroup, LineWriter, VCardVersion, VCardWriteError, insertion_point,
    lf_line_breaks, line_group_prefix, logical_line_groups, property_is, read_line,
    split_components,
};

/// The group of a line that would otherwise join a job it is not part of.
const STANDALONE: &str = "standalone";

struct Job {
    company: String,
    units: Vec<String>,
    title: Option<String>,
    /// The two lines, by the index they were read with.
    org: Option<usize>,
    title_line: Option<usize>,
    /// The two lines as they are stored.
    stored: [String; 2],
    read_only: bool,
}

/// What decides the pairing of an ORG or TITLE line.
#[derive(Clone)]
struct Slot {
    org: bool,
    /// Lowercased. Lines without one count as a group.
    group: Option<String>,
    has_text: bool,
}

/// The line that makes a job with each line, if any.
///
/// Each group is read by itself. Its only ORG and its only TITLE are one job
/// in either order, since a client can store the title first. In any other
/// group an ORG takes the first TITLE between it and the next ORG. A title
/// ahead of an ORG is not taken there: it can as well be a job without a
/// company, and showing it as one loses nothing. An ORG without text takes no
/// title, but counts: a client can write one for a job without a company.
fn partners(slots: &[Slot]) -> Vec<Option<usize>> {
    let mut groups = HashMap::<_, Vec<usize>>::new();
    for (at, slot) in slots.iter().enumerate() {
        if slot.org || slot.has_text {
            groups.entry(&slot.group).or_default().push(at);
        }
    }
    let mut partners = vec![None; slots.len()];
    for members in groups.values() {
        let mut join = |org: usize, title: usize| {
            partners[org] = Some(title);
            partners[title] = Some(org);
        };
        if let &[title, org] = members.as_slice()
            && !slots[title].org
            && slots[org].org
        {
            if slots[org].has_text {
                join(org, title);
            }
            continue;
        }
        let mut open = None;
        for &at in members {
            if slots[at].org {
                open = slots[at].has_text.then_some(at);
            } else if let Some(org) = open.take() {
                join(org, at);
            }
        }
    }
    partners
}

struct JobLine {
    index: usize,
    slot: Slot,
    text: String,
    units: Vec<String>,
    stored: String,
    read_only: bool,
}

/// The ORG and TITLE lines of a card, in order.
#[derive(Default)]
pub(super) struct Jobs {
    lines: Vec<JobLine>,
}

/// The units without the empty ones after the last. Apple's clients write
/// `ORG:Acme;` for a company alone. A user expects no blank department there,
/// nor a copy to a provider with one department refused for it. An empty unit
/// ahead of another says which level that one is, so it stays.
fn without_empty_end(mut units: Vec<String>) -> Vec<String> {
    while units.last().is_some_and(String::is_empty) {
        units.pop();
    }
    units
}

fn group_of(logical: &str) -> Option<String> {
    line_group_prefix(logical).map(str::to_ascii_lowercase)
}

impl Jobs {
    /// Read a line. Every property but ORG and TITLE is passed over.
    pub(super) fn read(&mut self, index: usize, logical: &str, line: &ContentLine) {
        let org = line.name == "ORG";
        let (text, units) = if org {
            let mut parts = split_components(line).into_iter();
            let company = parts.next().unwrap_or_default();
            (company, without_empty_end(parts.collect()))
        } else if line.name == "TITLE" {
            (line.text(&line.value), Vec::new())
        } else {
            return;
        };
        self.lines.push(JobLine {
            index,
            slot: Slot {
                org,
                group: group_of(logical),
                has_text: !text.is_empty() || units.iter().any(|part| !part.is_empty()),
            },
            text,
            units,
            stored: logical.to_string(),
            read_only: is_derived(line),
        });
    }

    /// The jobs, each where its ORG stands, or its title when it has none.
    /// Titles left over are rows of their own, so that an edit keeps each.
    fn rows(&self) -> Vec<Job> {
        let slots = self
            .lines
            .iter()
            .map(|line| line.slot.clone())
            .collect::<Vec<_>>();
        let partners = partners(&slots);
        self.lines
            .iter()
            .zip(partners)
            .filter(|(line, partner)| line.slot.has_text && (line.slot.org || partner.is_none()))
            .map(|(line, partner)| {
                let (org, title) = if line.slot.org {
                    (Some(line), partner.map(|at| &self.lines[at]))
                } else {
                    (None, Some(line))
                };
                let stored =
                    |line: Option<&JobLine>| line.map_or_else(String::new, |l| l.stored.clone());
                Job {
                    units: org.map_or_else(Vec::new, |line| line.units.clone()),
                    company: org.map_or_else(String::new, |line| line.text.clone()),
                    title: title.map(|line| line.text.clone()),
                    org: org.map(|line| line.index),
                    title_line: title.map(|line| line.index),
                    stored: [stored(org), stored(title)],
                    read_only: org.into_iter().chain(title).any(|line| line.read_only),
                }
            })
            .collect()
    }

    /// The rows as the shared card shows them.
    pub(super) fn organizations(&self, owner: &str) -> Vec<ContactOrganization> {
        organizations(&self.rows(), owner)
    }
}

/// The id is minted from both lines, so it no longer resolves once another
/// client replaced either.
fn organizations(rows: &[Job], owner: &str) -> Vec<ContactOrganization> {
    let mut ids = EntryIds::new(owner);
    rows.iter()
        .map(|row| {
            let id = ids.mint(&row.stored.join("\n"));
            ContactOrganization {
                id: Some(if row.read_only { id.read_only() } else { id }),
                units: row.units.clone(),
                company: row.company.clone(),
                title: row.title.clone(),
            }
        })
        .collect()
}

/// What a submitted list does to the ORG and TITLE lines of a card. `None`
/// leaves them as they are. With no `groups` every row is new.
pub(super) fn edit_organizations(
    groups: &[LineGroup<'_>],
    owner: &str,
    new: Option<&[ContactOrganization]>,
    version: VCardVersion,
) -> Result<Option<ListEdit>, VCardWriteError> {
    let Some(new) = new else {
        return Ok(None);
    };
    let mut card = Jobs::default();
    let mut content = HashMap::new();
    for (index, group) in groups.iter().enumerate() {
        if group.nested
            || !(property_is(&group.logical, "ORG") || property_is(&group.logical, "TITLE"))
        {
            continue;
        }
        if let Some(line) = read_line(&group.logical, version) {
            card.read(index, &group.logical, &line);
            content.insert(index, line);
        }
    }
    let rows = card.rows();
    let shown = organizations(&rows, owner);
    // A form sends CRLF, and an empty text for a field left blank.
    let new = new
        .iter()
        .map(|row| ContactOrganization {
            id: row.id.clone(),
            units: without_empty_end(row.units.iter().map(|unit| lf_line_breaks(unit)).collect()),
            company: lf_line_breaks(&row.company),
            title: row
                .title
                .as_deref()
                .filter(|title| !title.is_empty())
                .map(lf_line_breaks),
        })
        .filter(|row| {
            !row.company.is_empty()
                || row.units.iter().any(|u| !u.is_empty())
                || row.title.is_some()
        })
        .collect::<Vec<_>>();
    if unchanged(&shown, &new, true) {
        return Ok(None);
    }

    let replaced = rows
        .iter()
        .filter(|row| !row.read_only)
        .flat_map(|row| [row.org, row.title_line])
        .flatten()
        .collect::<HashSet<_>>();
    // New lines go ahead of a last line that is cut off.
    let at = insertion_point(groups);
    let (before, after): (Vec<_>, Vec<_>) = (0..groups.len())
        .filter(|index| content.contains_key(index) && !replaced.contains(index))
        .partition(|index| *index < at);

    let pairs = pair(&shown, &new);
    // The groups of the lines that stay, but for titles alone.
    let used = groups
        .iter()
        .enumerate()
        .filter(|(index, group)| !replaced.contains(index) && !property_is(&group.logical, "TITLE"))
        .filter_map(|(_, group)| group_of(&group.logical))
        .collect::<HashSet<_>>();

    let mut planned = Vec::new();
    for (row, pair) in new.iter().zip(pairs) {
        let stored = match pair {
            Some(index) if rows[index].read_only => {
                if shown[index].likeness(row) == Some(Likeness::Exact) {
                    continue;
                }
                // What the user made of it is written beside it.
                None
            }
            pair => pair.map(|index| &rows[index]),
        };
        let org = stored.and_then(|job| job.org);
        let same_org = org.is_some()
            && stored.is_some_and(|job| job.company == row.company && job.units == row.units);
        // An ORG without any text shows no organization.
        let has_org =
            same_org || !row.company.is_empty() || row.units.iter().any(|unit| !unit.is_empty());
        if !has_org && row.title.is_none() {
            continue;
        }
        // The group is what holds the two lines together, and a client's own
        // label on them. A line the row gains takes it, and nothing else.
        let title_line = stored.and_then(|job| job.title_line);
        let prefix = org
            .or(title_line)
            .and_then(|index| line_group_prefix(&groups[index].logical))
            .map(str::to_string);
        planned.push(PlannedRow {
            row,
            org,
            title_line,
            same_org,
            has_org,
            prefix: prefix.clone(),
            stored_prefix: prefix,
            step: 0,
            displaced: false,
        });
    }
    let kept = |indices: &[usize]| {
        card.lines
            .iter()
            .filter(|line| indices.contains(&line.index))
            .map(|line| (Line::Kept(line.index), line.slot.clone()))
            .collect::<Vec<_>>()
    };
    place(
        &mut planned,
        &kept(&before),
        &kept(&after),
        &rows
            .iter()
            .filter(|row| row.read_only)
            .filter_map(|row| Some((row.org?, row.title_line?)))
            .collect::<Vec<_>>(),
        &used,
    );

    let mut writer = RowWriter {
        lines: LineWriter::new(version),
        groups,
        content: &content,
    };
    let mut next = groups.len();
    let mut written = Vec::new();
    for row in &planned {
        writer.row(row)?;
        written.push([row.has_org, row.row.title.is_some()].map(|has| {
            has.then(|| {
                next += 1;
                next - 1
            })
        }));
    }
    let out = writer.lines.out;

    let mut result = Jobs::default();
    for index in before {
        result.read(index, &groups[index].logical, &content[&index]);
    }
    // A line that stays can change its meaning with the lines around it, and
    // only lines an update cannot change stay. Joining two of them would show
    // a job the contact never had. Where only another of the user's jobs could
    // still hold them apart, that job is not moved off its label to do it.
    for (index, group) in logical_line_groups(&out).enumerate() {
        if let Some(line) = read_line(&group.logical, version) {
            result.read(groups.len() + index, &group.logical, &line);
        }
    }
    for index in &after {
        result.read(*index, &groups[*index].logical, &content[index]);
    }
    let (last, first): (Vec<_>, Vec<_>) = rows
        .iter()
        .filter(|row| row.read_only)
        .map(|row| [row.org, row.title_line])
        .partition(|lines| {
            lines
                .iter()
                .flatten()
                .next()
                .is_some_and(|line| after.contains(line))
        });
    let expected = first
        .into_iter()
        .chain(written)
        .chain(last)
        .collect::<Vec<_>>();
    let result = result
        .rows()
        .iter()
        .map(|row| [row.org, row.title_line])
        .collect::<Vec<_>>();
    if result != expected {
        return Err(VCardWriteError {
            field: "organization",
            reason: "separates derived properties, which cannot be changed",
        });
    }
    Ok(Some(ListEdit { replaced, out }))
}

/// A submitted row that is written, and the group it is written in.
struct PlannedRow<'a> {
    row: &'a ContactOrganization,
    /// The lines it had.
    org: Option<usize>,
    title_line: Option<usize>,
    same_org: bool,
    has_org: bool,
    prefix: Option<String>,
    stored_prefix: Option<String>,
    /// How many groups a title without a company was moved on from.
    step: usize,
    /// Whether a company was moved out of its group.
    displaced: bool,
}

/// A line of the edited card: one that stays, or one of a planned row.
#[derive(Clone, Copy, PartialEq)]
enum Line {
    Kept(usize),
    Org(usize),
    Title(usize),
}

fn standalone_groups() -> impl Iterator<Item = String> {
    std::iter::once(STANDALONE.to_string())
        .chain((2..).map(|number| format!("{STANDALONE}{number}")))
}

impl PlannedRow<'_> {
    /// Move a title on to the next group it can have: its own, then none, then
    /// a name of its own. A name an earlier edit gave a title is used again,
    /// so an update made twice writes the same.
    fn advance(&mut self, used: &HashSet<String>) {
        self.step += 1;
        let own = self.stored_prefix.as_deref().map(str::to_ascii_lowercase);
        self.prefix = own
            .is_some()
            .then_some(None)
            .into_iter()
            .chain(
                standalone_groups()
                    .filter(|name| !used.contains(name) && own.as_ref() != Some(name))
                    .map(Some),
            )
            .nth(self.step - 1)
            .flatten();
    }

    fn group(&self) -> Option<String> {
        self.prefix.as_deref().map(str::to_ascii_lowercase)
    }
}

/// Choose the groups in which the planned rows read back as submitted, moving
/// a row only when its own group makes it part of another job.
///
/// A title without a company leaves a group where it would get one. A company
/// leaves only for a line that stays, and then for a group of its own, so that
/// it drives out no title there and is tied to no other job. The titles are
/// then placed afresh, since one may have left because of that company.
///
/// `used` holds the groups that no row is moved to. A title is moved to no
/// company's group either.
fn place(
    planned: &mut [PlannedRow<'_>],
    before: &[(Line, Slot)],
    after: &[(Line, Slot)],
    kept_jobs: &[(usize, usize)],
    used: &HashSet<String>,
) {
    // A group that only replaced lines had is free again, so that an update
    // made twice writes the same.
    let mut occupied = before
        .iter()
        .chain(after)
        .filter_map(|(_, slot)| slot.group.clone())
        .chain(planned.iter().filter_map(PlannedRow::group))
        .collect::<HashSet<_>>();
    loop {
        // Only where the companies are now, which is what a repeated update
        // finds.
        let reserved = planned
            .iter()
            .filter(|row| row.has_org)
            .filter_map(PlannedRow::group)
            .chain(used.iter().cloned())
            .collect::<HashSet<_>>();
        let mut lines = before.to_vec();
        for (at, row) in planned.iter().enumerate() {
            let slot = |org| Slot {
                org,
                group: row.group(),
                has_text: true,
            };
            if row.has_org {
                lines.push((Line::Org(at), slot(true)));
            }
            if row.row.title.is_some() {
                lines.push((Line::Title(at), slot(false)));
            }
        }
        lines.extend_from_slice(after);
        let (lines, slots): (Vec<_>, Vec<_>) = lines.into_iter().unzip();
        let partners = partners(&slots);
        let partner = |at: usize| partners[at].map(|at| lines[at]);

        let joined = lines.iter().enumerate().find_map(|(at, line)| match *line {
            Line::Title(row) if !planned[row].has_org && partner(at).is_some() => Some(row),
            _ => None,
        });
        if let Some(row) = joined {
            planned[row].advance(&reserved);
            continue;
        }

        // The rows that make a line that stays part of another job.
        let mut wrong = Vec::new();
        for (at, line) in lines.iter().enumerate() {
            let Line::Kept(index) = *line else {
                continue;
            };
            if let Some(Line::Org(row)) = partner(at) {
                wrong.push(row);
            } else if let Some((_, title)) = kept_jobs.iter().find(|(org, _)| *org == index)
                && partner(at) != Some(Line::Kept(*title))
            {
                let here =
                    (0..planned.len()).filter(|row| planned[*row].group() == slots[at].group);
                wrong.extend(here);
            }
        }
        // A second title is enough to part two lines, so titles go first.
        let titles = wrong
            .iter()
            .copied()
            .filter(|row| !planned[*row].has_org)
            .collect::<HashSet<_>>();
        if !titles.is_empty() {
            for row in titles {
                planned[row].advance(&reserved);
            }
            continue;
        }
        wrong.retain(|row| !planned[*row].displaced);
        if wrong.is_empty() {
            return;
        }
        for row in wrong {
            if planned[row].displaced {
                continue;
            }
            let own =
                standalone_groups().find(|name| !used.contains(name) && !occupied.contains(name));
            occupied.extend(own.clone());
            planned[row].displaced = true;
            planned[row].prefix = own;
        }
        for row in planned.iter_mut().filter(|row| !row.has_org) {
            row.step = 0;
            row.prefix.clone_from(&row.stored_prefix);
        }
    }
}

struct RowWriter<'a> {
    lines: LineWriter,
    groups: &'a [LineGroup<'a>],
    content: &'a HashMap<usize, ContentLine>,
}

fn named(prefix: Option<&str>, property: &str) -> String {
    prefix.map_or_else(
        || property.to_string(),
        |prefix| format!("{prefix}.{property}"),
    )
}

impl RowWriter<'_> {
    fn row(&mut self, planned: &PlannedRow<'_>) -> Result<(), VCardWriteError> {
        let regrouped = planned.prefix != planned.stored_prefix;
        let prefix = planned.prefix.as_deref();
        if planned.has_org {
            self.org(
                planned.row,
                planned.org,
                planned.same_org,
                regrouped,
                prefix,
            )?;
        }
        if let Some(title) = planned.row.title.as_deref() {
            self.title(title, planned.title_line, regrouped, prefix)?;
        }
        Ok(())
    }

    /// Write a stored line as it is, but for a group it was moved to.
    fn stored(&mut self, index: usize, regrouped: bool, prefix: Option<&str>) {
        let group = &self.groups[index];
        if !regrouped {
            group.push_verbatim(&mut self.lines.out);
            return;
        }
        // The old group can be folded.
        let mut skip = line_group_prefix(&group.logical).map_or(0, |stored| stored.len() + 1);
        let mut moved = false;
        for (at, line) in group.physical.iter().enumerate() {
            let text = if at == 0 {
                line
            } else {
                line.strip_prefix([' ', '\t']).unwrap_or(line)
            };
            if moved {
                self.lines.out.push_str(line);
            } else if skip >= text.len() {
                skip -= text.len();
                continue;
            } else {
                self.lines.out.push_str(&named(prefix, &text[skip..]));
                moved = true;
            }
            self.lines.out.push_str("\r\n");
        }
    }

    fn org(
        &mut self,
        row: &ContactOrganization,
        stored: Option<usize>,
        same: bool,
        regrouped: bool,
        prefix: Option<&str>,
    ) -> Result<(), VCardWriteError> {
        const FIELD: &str = "organization name";
        let name = named(prefix, "ORG");
        let fields = std::iter::once(&row.company).chain(&row.units);
        let Some(index) = stored else {
            let parts = fields.map(String::as_str).collect::<Vec<_>>();
            return self.lines.text(&name, FIELD, &parts);
        };
        let (group, line) = (&self.groups[index], &self.content[&index]);
        if same && !group.dangling {
            self.stored(index, regrouped, prefix);
            return Ok(());
        }
        let old = components(line, self.lines.version, 1);
        // Keep the wire spelling of untouched components. Empty slots are
        // significant too, since a department must never become the company.
        let parts = fields
            .enumerate()
            .map(|(index, text)| {
                old.get(index)
                    .filter(|part| part.text == *text)
                    .cloned()
                    .unwrap_or_else(|| Component::new(text.clone()))
            })
            .collect::<Vec<_>>();
        // SORT-AS spells the old name for sorting.
        let kept = line
            .raw_params(&group.logical)
            .filter(|(param, _)| same || *param != "SORT-AS")
            .collect();
        let head = Head::new(name, kept).without(&ENCODING);
        append_components(&mut self.lines, &head, FIELD, &parts)
    }

    fn title(
        &mut self,
        title: &str,
        stored: Option<usize>,
        regrouped: bool,
        prefix: Option<&str>,
    ) -> Result<(), VCardWriteError> {
        const FIELD: &str = "organization title";
        let Some(index) = stored else {
            return self.lines.text(&named(prefix, "TITLE"), FIELD, &[title]);
        };
        let (group, line) = (&self.groups[index], &self.content[&index]);
        let old = line.text(&line.value);
        if old == title && !group.dangling {
            self.stored(index, regrouped, prefix);
            return Ok(());
        }
        let head = Head::new(
            named(prefix, "TITLE"),
            line.raw_params(&group.logical).collect(),
        );
        rewrite_text(FIELD, (&old, title), line, &head, &mut self.lines)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{contact_from_vcard, vcard_from_patch};
    use super::*;
    use bifrost_types::{ContactCard, ContactEntryId, ContactPatch};

    fn read(source: &str) -> ContactCard {
        contact_from_vcard("/ab/1.vcf".into(), None, None, source).expect("card")
    }

    fn card(version: &str, body: &str) -> String {
        format!("BEGIN:VCARD\r\nVERSION:{version}\r\nFN:Ada\r\n{body}\r\nEND:VCARD\r\n")
    }

    fn values(rows: &[ContactOrganization]) -> Vec<(String, Vec<String>, Option<String>)> {
        rows.iter()
            .map(|row| (row.company.clone(), row.units.clone(), row.title.clone()))
            .collect()
    }

    /// Edit the list as a form does, check that it reads back and that the
    /// same update changes nothing more, and return the lines of the body.
    fn edit(
        version: &str,
        body: &str,
        change: impl Fn(&mut Vec<ContactOrganization>),
    ) -> Vec<String> {
        let source = card(version, body);
        let current = read(&source);
        let mut form = current.organizations.clone();
        change(&mut form);
        let patch = ContactPatch {
            organizations: Some(form.clone()),
            ..ContactPatch::default()
        };
        let written = vcard_from_patch(&current, &source, &patch)
            .expect("writable")
            .expect("changed");
        let again = read(&written);
        assert_eq!(
            values(&again.organizations),
            values(&form),
            "{body}: {written}"
        );
        let repeated = vcard_from_patch(&again, &written, &patch).expect("writable");
        assert_eq!(repeated, None, "{written}");
        written
            .replace("\r\n ", "")
            .lines()
            .filter(|line| {
                !["BEGIN", "VERSION", "FN:", "END"]
                    .iter()
                    .any(|at| line.starts_with(at))
            })
            .map(str::to_string)
            .collect()
    }

    const LABELLED: &str = "item1.ORG;SORT-AS=\"acme\";LANGUAGE=en:Acme;;R\\&D\r\nitem1.TITLE;LANGUAGE=en;ALTID=1:Engineer\r\nitem1.X-ABLabel:Previous";

    #[test]
    fn an_unchanged_list_writes_nothing() {
        for body in [
            LABELLED,
            "ORG:;Sales",
            "ORG:Acme\\;\\;Europe\r\nTITLE:A\\nB",
            "ORG:\\;",
            "ORG:Acme\r\nitem2.TITLE:X\r\nTITLE:Y",
        ] {
            let source = card("4.0", body);
            let current = read(&source);
            for ids in [true, false] {
                let mut rows = current.organizations.clone();
                for row in &mut rows {
                    row.title = row.title.as_deref().map(|text| text.replace('\n', "\r\n"));
                    row.title.get_or_insert_default();
                    if !ids {
                        row.id = None;
                    }
                }
                let patch = ContactPatch {
                    organizations: Some(rows),
                    ..ContactPatch::default()
                };
                let written = vcard_from_patch(&current, &source, &patch);
                assert_eq!(written, Ok(None), "{body}");
            }
        }
    }

    #[test]
    fn an_empty_end_of_a_company_is_no_department() {
        let source = card("4.0", "ORG:Acme;\r\nTITLE:A\r\nORG:Beta;;Lab;;");
        let current = read(&source);
        assert!(current.organizations[0].units.is_empty());
        assert_eq!(current.organizations[1].units, ["", "Lab"]);
        assert_eq!(
            edit("4.0", "ORG:Acme;\r\nTITLE:A", |rows| rows[0].title =
                Some("B".into())),
            ["ORG:Acme;", "TITLE:B"],
            "the line itself stays"
        );
        // A form with a box for the department sends it empty.
        let mut rows = current.organizations.clone();
        rows[0].units.push(String::new());
        let patch = ContactPatch {
            organizations: Some(rows),
            ..ContactPatch::default()
        };
        assert_eq!(vcard_from_patch(&current, &source, &patch), Ok(None));
    }

    /// The first write moves the directors to a group of their own, so their
    /// ids name nothing when it is made again.
    #[test]
    fn a_repeated_edit_keeps_what_equal_rows_do_not_show() {
        let written = edit(
            "4.0",
            "ORG:Acme\r\nTITLE:Engineer\r\nTITLE;LANGUAGE=en:Director\r\nTITLE;LANGUAGE=fr:Director",
            |rows| rows[0].title = None,
        );
        assert_eq!(
            written,
            [
                "ORG:Acme",
                "standalone.TITLE;LANGUAGE=en:Director",
                "standalone.TITLE;LANGUAGE=fr:Director"
            ]
        );
    }

    #[test]
    fn each_line_of_a_row_is_edited_on_its_own() {
        let label = "item1.X-ABLabel:Previous";
        let org = "item1.ORG;SORT-AS=\"acme\";LANGUAGE=en:Acme;;R\\&D";
        let title = "item1.TITLE;LANGUAGE=en;ALTID=1:Engineer";
        assert_eq!(
            edit("4.0", LABELLED, |rows| rows[0].title = Some("Lead".into())),
            [label, org, "item1.TITLE;LANGUAGE=en;ALTID=1:Lead"]
        );
        // The components it did not touch keep their place and their text.
        assert_eq!(
            edit("4.0", LABELLED, |rows| rows[0].company =
                rows[0].company.replace("Acme", "Apex")),
            [label, "item1.ORG;LANGUAGE=en:Apex;;R\\&D", title]
        );
        assert_eq!(
            edit("4.0", LABELLED, |rows| rows[0].title = None),
            [label, org]
        );
        assert_eq!(
            edit("4.0", LABELLED, |rows| {
                rows[0].company.clear();
                rows[0].units.clear();
            }),
            [label, title]
        );
        // A line the row gains takes the group and no parameter.
        assert_eq!(
            edit("4.0", &format!("{title}\r\n{label}"), |rows| rows[0]
                .company =
                "Acme".into()),
            [label, "item1.ORG:Acme", title]
        );
        // The label goes with the row it was on.
        assert!(edit("4.0", LABELLED, Vec::clear).is_empty());
        let encoded = "ORG;X-A=1;ENCODING=QUOTED-PRINTABLE;CHARSET=ISO-8859-1:=E5;b";
        assert_eq!(
            edit("2.1", encoded, |rows| rows[0].units[0] = "c".into()),
            ["ORG;X-A=1;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:=C3=A5;c"]
        );
    }

    #[test]
    fn a_row_edits_its_own_lines_and_no_other() {
        let first = "ORG:Acme\r\nTITLE;LANGUAGE=en:Director";
        let second = "ORG:Acme\r\nTITLE;LANGUAGE=fr:Directeur";
        let body = format!("{first}\r\n{second}");
        assert_eq!(
            edit("4.0", &body, |rows| rows.swap(0, 1)).join("\r\n"),
            format!("{second}\r\n{first}")
        );
        assert_eq!(
            edit("4.0", &body, |rows| {
                rows.remove(0);
            })
            .join("\r\n"),
            second
        );
        // Typed again, it takes nothing over.
        assert_eq!(
            edit("4.0", first, |rows| {
                rows[0].id = None;
                rows[0].title = Some("Chair".into());
            }),
            ["ORG:Acme", "TITLE:Chair"]
        );
        // Lines that show nothing are not the edit's to remove.
        assert_eq!(
            edit("4.0", "ORG:;\r\nTITLE:\r\nORG:Acme", |rows| rows[0]
                .company =
                "Apex".into()),
            ["ORG:;", "TITLE:", "ORG:Apex"]
        );
    }

    /// A title with no company of its own must not become another job's.
    #[test]
    fn a_title_does_not_join_the_organization_before_it() {
        assert_eq!(
            edit("4.0", "ORG:Acme\r\nTITLE:A\r\nTITLE;X-A=1:B", |rows| {
                rows[0].title = None;
            }),
            ["ORG:Acme", "standalone.TITLE;X-A=1:B"]
        );
        assert_eq!(
            edit(
                "4.0",
                "standalone.TEL:1\r\nORG:Acme\r\nORG:\r\nTITLE:B",
                |rows| rows[0].company = "Apex".into()
            ),
            [
                "standalone.TEL:1",
                "ORG:",
                "ORG:Apex",
                "standalone2.TITLE:B"
            ]
        );
        assert_eq!(
            edit(
                "4.0",
                "x.ORG:Acme\r\nx.TITLE:A\r\nx.TITLE;X-A=1:B\r\nx.X-ABLabel:L",
                |rows| rows[0].title = None
            ),
            ["x.X-ABLabel:L", "x.ORG:Acme", "TITLE;X-A=1:B"]
        );
        let encoded = "TITLE;CHARSET=ISO-8859-1;ENCODING=QUOTED-PRINTABLE:Pr=E9sident";
        assert_eq!(
            edit(
                "3.0",
                &format!("x.ORG:Acme\r\nx.TITLE:A\r\nx.{encoded}"),
                |rows| rows[0].title = None
            ),
            ["x.ORG:Acme", encoded]
        );
        // A new title gets the same group each time the update is made.
        let director = ContactOrganization {
            id: None,
            units: Vec::new(),
            company: String::new(),
            title: Some("Director".into()),
        };
        assert_eq!(
            edit("4.0", "ORG:Acme", |rows| rows.push(director.clone())),
            ["ORG:Acme", "standalone.TITLE:Director"]
        );
        assert_eq!(
            edit("4.0", "standalone.ORG:Beta\r\nORG:Acme", |rows| {
                rows.remove(0);
                rows.push(director.clone());
            }),
            ["ORG:Acme", "standalone.TITLE:Director"]
        );
        // A group can be folded.
        for title in ["x.\r\n TITLE:B", "x\r\n .TIT\r\n LE:B"] {
            assert_eq!(
                edit(
                    "4.0",
                    &format!("x.ORG:Acme\r\nx.TITLE:A\r\n{title}"),
                    |rows| rows[0].title = None
                ),
                ["x.ORG:Acme", "TITLE:B"]
            );
        }
    }

    /// A cut-off line ahead of an assistant's card is not the last line, and
    /// new lines go after it.
    #[test]
    fn a_title_does_not_join_a_cut_off_organization() {
        let source = "BEGIN:VCARD\r\nVERSION:2.1\r\nFN:Pat\r\nORG;DERIVED=TRUE;ENCODING=QUOTED-PRINTABLE:Acme=\r\nAGENT:BEGIN:VCARD\r\nFN:Assistant\r\nEND:VCARD\r\nEND:VCARD\r\n";
        let current = read(source);
        let mut rows = current.organizations.clone();
        rows.push(ContactOrganization {
            id: None,
            units: Vec::new(),
            company: String::new(),
            title: Some("Director".into()),
        });
        let patch = ContactPatch {
            organizations: Some(rows.clone()),
            ..ContactPatch::default()
        };
        let written = vcard_from_patch(&current, source, &patch)
            .unwrap()
            .expect("changed");
        assert_eq!(
            values(&read(&written).organizations),
            values(&rows),
            "{written}"
        );
    }

    #[test]
    fn a_renamed_organization_keeps_its_units_where_they_were() {
        for (stored, company, units, expected) in [
            ("Acme;;Unit", "Apex", vec!["", "Unit"], "Apex;;Unit"),
            ("Acme;;Unit", "Acme", vec!["", "Team"], "Acme;;Team"),
            ("Acme;;Unit", "Acme", vec![], "Acme"),
            ("Acme;Unit", "Apex", vec!["Team"], "Apex;Team"),
            ("Acme;Unit", "Acme", vec!["Unit", "Team"], "Acme;Unit;Team"),
            ("Acme;Unit", "Acme", vec!["Dept", "Unit"], "Acme;Dept;Unit"),
            ("Acme;;Unit", "Acme", vec!["Dept", "Unit"], "Acme;Dept;Unit"),
            (";Sales", "", vec!["Marketing"], ";Marketing"),
            (";Sales", "Acme", vec!["Sales"], "Acme;Sales"),
            (";Sales", "Acme", vec!["Marketing"], "Acme;Marketing"),
            ("Acme;Sales", "", vec!["Sales"], ";Sales"),
            (
                "Acme\\;Co;Unit",
                "Acme;Inc",
                vec!["Unit"],
                "Acme\\;Inc;Unit",
            ),
            ("A;B;C", "A;B", vec!["C"], "A\\;B;C"),
            ("A;B;C", "A", vec!["B;C"], "A;B\\;C"),
        ] {
            assert_eq!(
                edit("4.0", &format!("ORG:{stored}"), |rows| {
                    rows[0].company = company.into();
                    rows[0].units = units.iter().copied().map(str::to_owned).collect();
                }),
                [format!("ORG:{expected}")],
                "{stored} to {expected}"
            );
        }
    }

    #[test]
    fn v21_a_company_semicolon_never_starts_a_department() {
        assert_eq!(
            edit("2.1", "ORG:Old", |rows| rows[0].company = "A;B".into()),
            ["ORG;ENCODING=QUOTED-PRINTABLE:A=3BB"]
        );
    }

    #[test]
    fn a_new_name_keeps_its_empty_parts() {
        let source = card("4.0", "ORG:Acme");
        let current = read(&source);
        let mut rows = current.organizations.clone();
        for unit in ["Marketing", ""] {
            rows.push(ContactOrganization {
                id: None,
                units: vec![unit.into()],
                company: String::new(),
                title: None,
            });
        }
        let patch = ContactPatch {
            organizations: Some(rows),
            ..ContactPatch::default()
        };
        let written = vcard_from_patch(&current, &source, &patch).unwrap();
        assert_eq!(
            written.as_deref(),
            Some(&*card("4.0", "ORG:Acme\r\nORG:;Marketing"))
        );
    }

    #[test]
    fn a_cut_off_line_does_not_take_in_the_next() {
        let source = "BEGIN:VCARD\r\nVERSION:2.1\r\nFN:Ada\r\nORG;ENCODING=QUOTED-PRINTABLE:Acme=\r\nEND:VCARD\r\n";
        let current = read(source);
        let mut rows = current.organizations.clone();
        rows[0].title = Some("Director".into());
        let patch = ContactPatch {
            organizations: Some(rows.clone()),
            ..ContactPatch::default()
        };
        let written = vcard_from_patch(&current, source, &patch)
            .unwrap()
            .expect("changed");
        assert_eq!(values(&read(&written).organizations), values(&rows));
    }

    #[test]
    fn a_derived_line_is_never_written() {
        let derived = "ORG;DERIVED=TRUE:Acme";
        let title = "TITLE;DERIVED=TRUE:Director";
        let source = card(
            "4.0",
            &format!("{derived}\r\nORG:Beta\r\nTITLE:Chair\r\n{title}"),
        );
        let current = read(&source);
        assert_eq!(current.organizations.len(), 3);
        let patch = |rows: &[ContactOrganization]| ContactPatch {
            organizations: Some(rows.to_vec()),
            ..ContactPatch::default()
        };
        // Without Beta the two derived lines would read as one job.
        let mut rows = current.organizations.clone();
        rows.remove(1);
        assert!(vcard_from_patch(&current, &source, &patch(&rows)).is_err());

        let source = card("4.0", derived);
        let current = read(&source);
        assert_eq!(vcard_from_patch(&current, &source, &patch(&[])), Ok(None));
        let mut rows = current.organizations.clone();
        rows[0].title = Some("Chair".into());
        assert_eq!(
            vcard_from_patch(&current, &source, &patch(&rows)),
            Ok(Some(card(
                "4.0",
                &format!("{derived}\r\nORG:Acme\r\nTITLE:Chair")
            )))
        );
    }

    #[test]
    fn a_group_with_one_company_and_one_title_is_one_job() {
        let rows = |body: &str| values(&read(&card("4.0", body)).organizations);
        let job = |name: &str, title: &str| {
            let title = (!title.is_empty()).then(|| title.to_string());
            (name.to_string(), Vec::<String>::new(), title)
        };
        for (body, expected) in [
            ("TITLE:A\r\nORG:Acme", vec![job("Acme", "A")]),
            ("Item1.TITLE:A\r\nitem1.ORG:Acme", vec![job("Acme", "A")]),
            (
                "x.TITLE:A\r\nORG:Beta\r\nx.ORG:Acme\r\nTITLE:B",
                vec![job("Beta", "B"), job("Acme", "A")],
            ),
            // More of either and only the order can tell.
            (
                "TITLE:A\r\nORG:Acme\r\nTITLE:B",
                vec![job("", "A"), job("Acme", "B")],
            ),
            (
                "TITLE:A\r\nTITLE:B\r\nORG:Acme",
                vec![job("", "A"), job("", "B"), job("Acme", "")],
            ),
            (
                "TITLE:A\r\nORG:Acme\r\nORG:Beta",
                vec![job("", "A"), job("Acme", ""), job("Beta", "")],
            ),
            // Another client's job without a company.
            (
                "TITLE:A\r\nORG:\r\nORG:Acme",
                vec![job("", "A"), job("Acme", "")],
            ),
            (
                "ORG:Acme\r\nORG:\r\nTITLE:A",
                vec![job("Acme", ""), job("", "A")],
            ),
            ("TITLE:A\r\nORG:", vec![job("", "A")]),
            ("x.TITLE:A\r\nORG:Acme", vec![job("", "A"), job("Acme", "")]),
        ] {
            assert_eq!(rows(body), expected, "{body}");
        }
    }

    #[test]
    fn a_title_stored_first_is_edited_with_its_company() {
        let body = "item1.TITLE;LANGUAGE=en:A\r\nitem1.ORG;SORT-AS=\"acme\":Acme;R";
        assert_eq!(
            edit("4.0", body, |rows| rows[0].title = Some("B".into())),
            [
                "item1.ORG;SORT-AS=\"acme\":Acme;R",
                "item1.TITLE;LANGUAGE=en:B"
            ]
        );
        // A new company does not take the title of a job without one.
        assert_eq!(
            edit("4.0", "TITLE:A", |rows| rows.push(ContactOrganization {
                id: None,
                units: Vec::new(),
                company: "Acme".into(),
                title: None,
            })),
            ["standalone.TITLE:A", "ORG:Acme"]
        );
    }

    /// A company that has to leave its group drives no title out of another.
    #[test]
    fn a_company_leaves_a_derived_title_alone() {
        let derived = "x.TITLE;DERIVED=TRUE:Researcher";
        let remove = |body: &str, at: usize| {
            edit("4.0", body, |rows| {
                rows.remove(at);
            })
        };
        assert_eq!(
            remove(
                &format!("{derived}\r\nx.ORG;X-A=1:Acme\r\nx.ORG:Beta\r\nTITLE:Lecturer"),
                2
            ),
            [derived, "standalone.ORG;X-A=1:Acme", "TITLE:Lecturer"]
        );
        // The title had to leave only while the company was there.
        assert_eq!(
            edit(
                "4.0",
                &format!("{derived}\r\nx.TITLE:Lecturer\r\nx.ORG:Acme\r\nx.ORG:Beta"),
                |rows| {
                    rows.remove(3);
                    rows.swap(1, 2);
                }
            ),
            [derived, "standalone.ORG:Acme", "x.TITLE:Lecturer"]
        );
        // A company that holds two derived lines apart stays, whatever happens
        // in another group.
        let other = "y.TITLE;DERIVED=TRUE:Lecturer";
        let acme = "x.ORG;DERIVED=TRUE:Acme";
        let body = [
            derived,
            acme,
            other,
            "x.ORG:Beta",
            "y.ORG:Society",
            "y.TITLE:Chair",
        ];
        assert_eq!(
            edit("4.0", &body.join("\r\n"), |rows| rows[4].title = None),
            [derived, acme, other, "x.ORG:Beta", "standalone.ORG:Society"]
        );
    }

    /// Each company that has to leave gets a group of its own, and the same one
    /// when the update is made again.
    #[test]
    fn a_company_that_leaves_shares_its_group_with_no_other_job() {
        let researcher = "x.TITLE;DERIVED=TRUE:Researcher";
        let lecturer = "y.TITLE;DERIVED=TRUE:Lecturer";
        let body = [
            researcher, "x.ORG:A", "x.ORG:B", lecturer, "y.ORG:C", "y.ORG:D",
        ];
        assert_eq!(
            edit("4.0", &body.join("\r\n"), |rows| {
                rows.remove(5);
                rows.remove(2);
                rows.swap(1, 2);
            }),
            [
                researcher,
                lecturer,
                "standalone.ORG:A",
                "standalone2.ORG:C"
            ]
        );
        let new = |name: &str, title: Option<&str>| ContactOrganization {
            id: None,
            units: Vec::new(),
            company: name.into(),
            title: title.map(Into::into),
        };
        let pair = ["TITLE;DERIVED=TRUE:Researcher", "ORG:Acme"];
        assert_eq!(
            edit("4.0", &pair.join("\r\n"), |rows| {
                rows.push(new("Beta", Some("Engineer")));
                rows.push(new("", Some("Lecturer")));
            }),
            [
                pair[0],
                pair[1],
                "standalone.ORG:Beta",
                "standalone.TITLE:Engineer",
                "standalone2.TITLE:Lecturer"
            ]
        );
        assert_eq!(
            edit("4.0", pair[0], |rows| rows.push(new("Acme", None))),
            [pair[0], "standalone.ORG:Acme"]
        );
        // The group a company left is free for a title, the first time too.
        let kept = "standalone.TITLE;DERIVED=TRUE:Researcher";
        let body = [kept, "standalone.ORG:A", "standalone.ORG:B", "ORG:C"];
        assert_eq!(
            edit("4.0", &body.join("\r\n"), |rows| {
                rows.remove(2);
                rows.push(new("", Some("Lecturer")));
            }),
            [
                kept,
                "standalone2.ORG:A",
                "ORG:C",
                "standalone.TITLE:Lecturer"
            ]
        );
    }

    /// Every short card, under each kind of edit: the rows read back as
    /// submitted, the same update changes nothing more, and only two rows that
    /// can't be changed can refuse an edit.
    #[test]
    fn any_arrangement_of_lines_can_be_edited() {
        const LINES: [&str; 5] = [
            "ORG:",
            "ORG:o",
            "ORG;DERIVED=TRUE:o",
            "TITLE:t",
            "TITLE;DERIVED=TRUE:t",
        ];
        const LENGTH: u32 = 3;
        let writable =
            |row: &ContactOrganization| !row.id.as_ref().is_some_and(ContactEntryId::is_read_only);
        // The rows of the lines that stay do not take part in the order.
        let split = |rows: &[ContactOrganization]| {
            let (edited, stay): (Vec<_>, Vec<_>) = rows.iter().cloned().partition(writable);
            let mut stay = values(&stay);
            stay.sort();
            (values(&edited), stay)
        };
        for number in 0..10_usize.pow(LENGTH) {
            let picks = (0..LENGTH).map(|at| number / 10_usize.pow(at) % 10);
            let lines = picks
                .enumerate()
                .map(|(at, pick)| {
                    let group = if pick < 5 { "" } else { "x." };
                    let line = LINES[pick % 5];
                    if line == "ORG:" {
                        format!("{group}{line}")
                    } else {
                        format!("{group}{line}{at}")
                    }
                })
                .collect::<Vec<_>>();
            let source = card("4.0", &lines.join("\r\n"));
            let current = read(&source);
            let shown = &current.organizations;
            let mut forms = vec![shown.iter().rev().cloned().collect::<Vec<_>>()];
            for (at, row) in shown.iter().enumerate().filter(|(_, row)| writable(row)) {
                let mut form = shown.clone();
                form.remove(at);
                forms.push(form);
                if row.title.is_some() && !row.company.is_empty() {
                    let mut form = shown.clone();
                    form[at].title = None;
                    forms.push(form.clone());
                    form[at] = row.clone();
                    form[at].company.clear();
                    forms.push(form);
                }
            }
            for (name, title) in [("new", None), ("", Some("new")), ("new", Some("new"))] {
                let mut form = shown.clone();
                form.insert(
                    0,
                    ContactOrganization {
                        id: None,
                        units: Vec::new(),
                        company: name.into(),
                        title: title.map(Into::into),
                    },
                );
                forms.push(form);
            }
            for form in forms {
                let patch = ContactPatch {
                    organizations: Some(form.clone()),
                    ..ContactPatch::default()
                };
                match vcard_from_patch(&current, &source, &patch) {
                    Ok(written) => {
                        let written = written.unwrap_or_else(|| source.clone());
                        assert_eq!(
                            split(&read(&written).organizations),
                            split(&form),
                            "{source} to {written}"
                        );
                        let again = vcard_from_patch(&read(&written), &written, &patch);
                        assert_eq!(again, Ok(None), "{source} to {written}");
                    }
                    Err(_) => assert!(
                        ["", "x."].iter().any(|group| {
                            let has = |line: &str| {
                                lines
                                    .iter()
                                    .any(|l| l.starts_with(&format!("{group}{line}")))
                            };
                            has("ORG;") && has("TITLE;")
                        }) && shown.iter().filter(|row| !writable(row)).count() > 1,
                        "{source} to {form:?}"
                    ),
                }
            }
        }
    }
}
