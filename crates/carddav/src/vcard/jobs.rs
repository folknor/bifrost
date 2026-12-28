//! Reads the ORG and TITLE lines of a card as organizations, and writes a
//! submitted list of them onto those lines.
//!
//! A row is an ORG line with the TITLE that belongs to it. Which one does is
//! decided by the lines before it, so [`Jobs`] answers that for the reader and
//! the writer both, and the writer reads its own result back. Each of the two
//! lines is kept or rewritten on its own: a user who corrects a job title
//! expects the company's label and language in other clients to stay.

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

/// The group of a title that would otherwise join the organization before it.
const STANDALONE: &str = "standalone";

#[derive(Default)]
struct Job {
    name: String,
    title: Option<String>,
    /// The two lines, by the index they were read with.
    org: Option<usize>,
    title_line: Option<usize>,
    /// The two lines as they are stored.
    stored: [String; 2],
    read_only: bool,
}

/// The organizations of a card, from its ORG and TITLE lines in order.
#[derive(Default)]
pub(super) struct Jobs {
    rows: Vec<Job>,
    /// The row that takes a title in the same group, with that group.
    open: Option<(usize, Option<String>)>,
}

fn group_of(logical: &str) -> Option<String> {
    line_group_prefix(logical).map(str::to_ascii_lowercase)
}

impl Jobs {
    /// Read a line. Every property but ORG and TITLE is passed over.
    pub(super) fn read(&mut self, index: usize, logical: &str, line: &ContentLine) {
        match line.name.as_str() {
            "ORG" => {
                self.open = None;
                let name = split_components(line)
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(";");
                if name.is_empty() {
                    return;
                }
                self.open = Some((self.rows.len(), group_of(logical)));
                self.rows.push(Job {
                    name,
                    org: Some(index),
                    stored: [logical.to_string(), String::new()],
                    read_only: is_derived(line),
                    ..Job::default()
                });
            }
            "TITLE" => {
                let title = line.text(&line.value);
                if title.is_empty() {
                    return;
                }
                let at = match self.open.take() {
                    Some((at, group)) if group == group_of(logical) => at,
                    open => {
                        // Unmatched and additional titles are rows of their
                        // own, so that an edit keeps each.
                        self.open = open;
                        self.rows.push(Job::default());
                        self.rows.len() - 1
                    }
                };
                let row = &mut self.rows[at];
                row.title = Some(title);
                row.title_line = Some(index);
                row.stored[1] = logical.to_string();
                row.read_only |= is_derived(line);
            }
            _ => {}
        }
    }

    /// The rows as the shared card shows them. The id is minted from both
    /// lines, so it no longer resolves once another client replaced either.
    pub(super) fn organizations(&self, owner: &str) -> Vec<ContactOrganization> {
        let mut ids = EntryIds::new(owner);
        self.rows
            .iter()
            .map(|row| {
                let id = ids.mint(&row.stored.join("\n"));
                ContactOrganization {
                    id: Some(if row.read_only { id.read_only() } else { id }),
                    name: row.name.clone(),
                    title: row.title.clone(),
                }
            })
            .collect()
    }

    fn lines(&self) -> Vec<[Option<usize>; 2]> {
        self.rows
            .iter()
            .map(|row| [row.org, row.title_line])
            .collect()
    }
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
    let shown = card.organizations(owner);
    // A form sends CRLF, and an empty text for a field left blank.
    let new = new
        .iter()
        .map(|row| ContactOrganization {
            id: row.id.clone(),
            name: lf_line_breaks(&row.name),
            title: row
                .title
                .as_deref()
                .filter(|title| !title.is_empty())
                .map(lf_line_breaks),
        })
        .filter(|row| !row.name.is_empty() || row.title.is_some())
        .collect::<Vec<_>>();
    if unchanged(&shown, &new, true) {
        return Ok(None);
    }

    let replaced = card
        .rows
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
    let mut result = Jobs::default();
    for index in before {
        result.read(index, &groups[index].logical, &content[&index]);
    }

    let pairs = pair(&shown, &new);
    // The groups the card still uses after the edit, but for titles alone.
    let used = groups
        .iter()
        .enumerate()
        .filter(|(index, group)| !replaced.contains(index) && !property_is(&group.logical, "TITLE"))
        .map(|(index, _)| index)
        .chain(
            new.iter()
                .zip(&pairs)
                .filter(|(row, _)| !row.name.is_empty())
                .filter_map(|(_, pair)| pair.map(|index| &card.rows[index]))
                .filter_map(|job| job.org.or(job.title_line)),
        )
        .filter_map(|index| group_of(&groups[index].logical))
        .collect::<HashSet<_>>();

    let mut writer = RowWriter {
        lines: LineWriter::new(version),
        open: result.open.as_ref().map(|(_, group)| group.clone()),
        next: groups.len(),
        standalone: free_group(&used),
        groups,
        content: &content,
    };
    let mut written = Vec::new();
    for (row, pair) in new.iter().zip(pairs) {
        let stored = match pair {
            Some(index) if card.rows[index].read_only => {
                if shown[index].likeness(row) == Some(Likeness::Exact) {
                    continue;
                }
                // What the user made of it is written beside it.
                None
            }
            pair => pair.map(|index| &card.rows[index]),
        };
        written.push(writer.row(row, stored)?);
    }
    let out = writer.lines.out;

    // A line that stays can change its meaning with the lines around it, and
    // only lines an update cannot change stay. Joining two of them would show
    // a job the contact never had.
    for (index, group) in logical_line_groups(&out).enumerate() {
        if let Some(line) = read_line(&group.logical, version) {
            result.read(groups.len() + index, &group.logical, &line);
        }
    }
    for index in &after {
        result.read(*index, &groups[*index].logical, &content[index]);
    }
    let (last, first): (Vec<_>, Vec<_>) = card
        .rows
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
        .chain(written.into_iter().filter(|lines| *lines != [None, None]))
        .chain(last)
        .collect::<Vec<_>>();
    if result.lines() != expected {
        return Err(VCardWriteError {
            field: "organization",
            reason: "separates derived properties, which cannot be changed",
        });
    }
    Ok(Some(ListEdit { replaced, out }))
}

/// A group name that puts a title with no line but such titles. One that an
/// earlier edit wrote is used again, so an update made twice writes the same.
fn free_group(used: &HashSet<String>) -> String {
    std::iter::once(STANDALONE.to_string())
        .chain((2..).map(|number| format!("{STANDALONE}{number}")))
        .find(|name| !used.contains(name))
        .unwrap_or_default()
}

struct RowWriter<'a> {
    lines: LineWriter,
    /// The group of the last ORG, while it has no title.
    open: Option<Option<String>>,
    /// The index the next line is read back with.
    next: usize,
    standalone: String,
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
    fn row(
        &mut self,
        row: &ContactOrganization,
        stored: Option<&Job>,
    ) -> Result<[Option<usize>; 2], VCardWriteError> {
        let org = stored.and_then(|job| job.org);
        let title_line = stored.and_then(|job| job.title_line);
        // The group is what holds the two lines together, and a client's own
        // label on them. A line the row gains takes it, and nothing else.
        let mut prefix = org
            .or(title_line)
            .and_then(|index| line_group_prefix(&self.groups[index].logical))
            .map(str::to_string);
        let same_name = org.filter(|_| stored.is_some_and(|job| job.name == row.name));
        // An ORG without any text shows no organization.
        let has_org = same_name.is_some() || row.name.split(';').any(|part| !part.is_empty());
        let mut written = [None, None];
        if has_org {
            self.org(row, org, same_name.is_some(), prefix.as_deref())?;
            self.open = Some(prefix.as_deref().map(str::to_ascii_lowercase));
            written[0] = Some(self.advance());
        }
        let Some(title) = row.title.as_deref() else {
            return Ok(written);
        };
        let joins = self.open == Some(prefix.as_deref().map(str::to_ascii_lowercase));
        let regrouped = !has_org && joins;
        if regrouped {
            prefix = prefix.is_none().then(|| self.standalone.clone());
        } else if joins {
            self.open = None;
        }
        self.title(title, title_line, regrouped, prefix.as_deref())?;
        written[1] = Some(self.advance());
        Ok(written)
    }

    fn advance(&mut self) -> usize {
        self.next += 1;
        self.next - 1
    }

    fn org(
        &mut self,
        row: &ContactOrganization,
        stored: Option<usize>,
        same: bool,
        prefix: Option<&str>,
    ) -> Result<(), VCardWriteError> {
        const FIELD: &str = "organization name";
        let name = named(prefix, "ORG");
        let Some(index) = stored else {
            // The shared name joins the components, so a separator in it is
            // written as one.
            let parts = row.name.split(';').collect::<Vec<_>>();
            return self.lines.text(&name, FIELD, &parts);
        };
        let (group, line) = (&self.groups[index], &self.content[&index]);
        if same && !group.dangling {
            group.push_verbatim(&mut self.lines.out);
            return Ok(());
        }
        let mut parts = components(line, self.lines.version, 1);
        if !same {
            parts = rename(&parts, &row.name);
        }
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
            if !regrouped {
                group.push_verbatim(&mut self.lines.out);
                return Ok(());
            }
            // Another group and the same line. The old one can be folded.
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
            return Ok(());
        }
        let head = Head::new(
            named(prefix, "TITLE"),
            line.raw_params(&group.logical).collect(),
        );
        rewrite_text(FIELD, (&old, title), line, &head, &mut self.lines)
    }
}

/// The components of an ORG after its joined name was edited to `new`: the
/// company, then its units.
///
/// Best effort, since the shared name does not say where a component ends.
/// Components still there at either end stay what they were, and as many texts
/// as there were between them are corrections in place. Otherwise the texts
/// between them become components, in the empty ones first. A unit does not
/// become the company because the company was removed.
fn rename(parts: &[Component], new: &str) -> Vec<Component> {
    let filled = parts
        .iter()
        .enumerate()
        .filter(|(_, part)| !part.text.is_empty())
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let (mut first, mut last) = (0, filled.len());
    let mut rest = Some(new);
    while first < last
        && let Some(after) = rest.and_then(|rest| rest.strip_prefix(&*parts[filled[first]].text))
        && (after.is_empty() || after.starts_with(';'))
    {
        rest = after.strip_prefix(';');
        first += 1;
    }
    while first < last
        && let Some(before) =
            rest.and_then(|rest| rest.strip_suffix(&*parts[filled[last - 1]].text))
        && (before.is_empty() || before.ends_with(';'))
    {
        rest = before.strip_suffix(';');
        last -= 1;
    }
    let texts = rest.map_or_else(Vec::new, |rest| rest.split(';').collect());

    let count = |index: &usize| parts[*index].text.split(';').count();
    if filled[first..last].iter().map(count).sum::<usize>() == texts.len() {
        let mut edited = parts.to_vec();
        let mut texts = texts.into_iter();
        for index in &filled[first..last] {
            let text = texts
                .by_ref()
                .take(count(index))
                .collect::<Vec<_>>()
                .join(";");
            if edited[*index].text != text {
                edited[*index] = Component::new(text);
            }
        }
        return edited;
    }

    let start = first.checked_sub(1).map_or(0, |index| filled[index] + 1);
    let end = filled.get(last).copied().unwrap_or(parts.len());
    let vacant = parts[start..end]
        .iter()
        .filter(|part| part.text.is_empty())
        .count();
    let least = vacant.max(usize::from(start == 0 && last < filled.len()));
    let mut between = texts
        .into_iter()
        .map(|text| Component::new(text.to_string()))
        .collect::<Vec<_>>();
    if between.len() < least {
        between.resize_with(least, Component::default);
    }
    let mut edited = parts[..start].to_vec();
    edited.append(&mut between);
    edited.extend_from_slice(&parts[end..]);
    while edited.len() > 1 && edited.last().is_some_and(|part| part.text.is_empty()) {
        edited.pop();
    }
    edited
}

#[cfg(test)]
mod tests {
    use super::super::{contact_from_vcard, vcard_from_patch};
    use super::*;
    use bifrost_types::{ContactCard, ContactPatch};

    fn read(source: &str) -> ContactCard {
        contact_from_vcard("/ab/1.vcf".into(), None, None, source).expect("card")
    }

    fn card(version: &str, body: &str) -> String {
        format!("BEGIN:VCARD\r\nVERSION:{version}\r\nFN:Ada\r\n{body}\r\nEND:VCARD\r\n")
    }

    fn values(rows: &[ContactOrganization]) -> Vec<(String, Option<String>)> {
        rows.iter()
            .map(|row| (row.name.clone(), row.title.clone()))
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
            edit("4.0", LABELLED, |rows| rows[0].name =
                rows[0].name.replace("Acme", "Apex")),
            [label, "item1.ORG;LANGUAGE=en:Apex;;R\\&D", title]
        );
        assert_eq!(
            edit("4.0", LABELLED, |rows| rows[0].title = None),
            [label, org]
        );
        assert_eq!(
            edit("4.0", LABELLED, |rows| rows[0].name.clear()),
            [label, title]
        );
        // A line the row gains takes the group and no parameter.
        assert_eq!(
            edit("4.0", &format!("{title}\r\n{label}"), |rows| rows[0].name =
                "Acme".into()),
            [label, "item1.ORG:Acme", title]
        );
        // The label goes with the row it was on.
        assert!(edit("4.0", LABELLED, Vec::clear).is_empty());
        let encoded = "ORG;X-A=1;ENCODING=QUOTED-PRINTABLE;CHARSET=ISO-8859-1:=E5;b";
        assert_eq!(
            edit("2.1", encoded, |rows| rows[0].name = "\u{e5};c".into()),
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
            edit("4.0", "ORG:;\r\nTITLE:\r\nORG:Acme", |rows| rows[0].name =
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
                "standalone.TEL:1\r\nORG:Acme\r\nx.ORG:Beta\r\nTITLE:B",
                |rows| {
                    rows.remove(1);
                }
            ),
            ["standalone.TEL:1", "ORG:Acme", "standalone2.TITLE:B"]
        );
        assert_eq!(
            edit(
                "4.0",
                "x.ORG:Acme\r\ny.ORG:Beta\r\nx.TITLE;X-A=1:B\r\nx.X-ABLabel:L",
                |rows| {
                    rows.remove(1);
                }
            ),
            ["x.X-ABLabel:L", "x.ORG:Acme", "TITLE;X-A=1:B"]
        );
        let encoded = "TITLE;CHARSET=ISO-8859-1;ENCODING=QUOTED-PRINTABLE:Pr=E9sident";
        assert_eq!(
            edit(
                "3.0",
                &format!("x.ORG:Acme\r\ny.ORG:Beta\r\nx.{encoded}"),
                |rows| {
                    rows.remove(1);
                }
            ),
            ["x.ORG:Acme", encoded]
        );
        // A new title gets the same group each time the update is made.
        let director = ContactOrganization {
            id: None,
            name: String::new(),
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
                    &format!("x.ORG:Acme\r\ny.ORG:Beta\r\n{title}"),
                    |rows| {
                        rows.remove(1);
                    }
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
            name: String::new(),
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
        for (stored, new, expected) in [
            ("Acme;;Unit", "Apex;Unit", "Apex;;Unit"),
            ("Acme;;Unit", "Acme;Team", "Acme;;Team"),
            ("Acme;;Unit", "Acme", "Acme"),
            ("Acme;Unit", "Apex;Team", "Apex;Team"),
            ("Acme;Unit", "Acme;Unit;Team", "Acme;Unit;Team"),
            ("Acme;Unit", "Acme;Dept;Unit", "Acme;Dept;Unit"),
            ("Acme;;Unit", "Acme;Dept;Unit", "Acme;Dept;Unit"),
            (";Sales", "Marketing", ";Marketing"),
            (";Sales", "Acme;Sales", "Acme;Sales"),
            (";Sales", "Acme;Marketing", "Acme;Marketing"),
            ("Acme;Sales", "Sales", ";Sales"),
            ("Acme\\;Co;Unit", "Acme;Inc;Unit", "Acme\\;Inc;Unit"),
        ] {
            assert_eq!(
                edit("4.0", &format!("ORG:{stored}"), |rows| rows[0].name =
                    new.into()),
                [format!("ORG:{expected}")],
                "{stored} to {new}"
            );
        }
    }

    #[test]
    fn a_new_name_keeps_its_empty_parts() {
        let source = card("4.0", "ORG:Acme");
        let current = read(&source);
        let mut rows = current.organizations.clone();
        for name in [";Marketing", ";"] {
            rows.push(ContactOrganization {
                id: None,
                name: name.into(),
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
        let source = card("4.0", &format!("{derived}\r\nx.ORG:Beta\r\n{title}"));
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
}
