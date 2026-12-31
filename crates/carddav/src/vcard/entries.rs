//! Writes a submitted list of emails, phones or addresses onto the lines a
//! card has.
//!
//! `bifrost_types::contact::entries` decides which line each row edits. A line
//! whose row says the same is written again byte for byte. An edited one keeps
//! its group and every parameter that still fits it, since those are what
//! other clients show beside the value: a user who corrects a number expects
//! its label there to stay with it, and not to move to another number.

use std::collections::{HashMap, HashSet};

use bifrost_types::contact::entries::{
    AddressChange, ContactEntry, ContactEntryId, EntryIds, Likeness, pair, pair_lines, rerank,
    unchanged,
};
use bifrost_types::{ContactAddress, ContactEmail, ContactPhone};

use super::component::{Component, append as append_components, components};
use super::{
    ContentLine, LineGroup, LineWriter, VCardVersion, VCardWriteError, address_from_adr,
    append_address, append_email, append_phone, has_type_primary, is_bare_uri, line_group_prefix,
    logical_line_groups, mark_lowest_preference_primary, preference_ordinal, property_is,
    read_line, split_components, type_from_params, type_param, writable_text,
};

/// What names a card among others. A file name can recur in another book, and
/// clearing a note in one must leave the other alone, so it is the whole URL.
/// Servers spell one href in several ways, and a row read under one spelling
/// has to name its entry under the other, so it is the shared identity.
pub(super) fn owner(uri: &str) -> String {
    bifrost_dav_core::dav_href_key(uri).to_text()
}

/// Whether the submitted rows say what the card shows, so that nothing is
/// written.
///
/// An id is made from the stored line, and a server can spell that line one
/// way in a listing and another when the contact is fetched for the update.
/// This same update made before changes lines too. An id that names nothing
/// here can't ask for more than its row says, and a user who saves an unedited
/// form expects no write.
pub(super) fn restates<T: ContactEntry>(shown: &[T], new: &[T]) -> bool {
    let known = |id: &ContactEntryId| {
        shown
            .iter()
            .filter_map(ContactEntry::id)
            .any(|stored| stored.same_entry(id))
    };
    unchanged(shown, new, true)
        || (shown.len() == new.len()
            && shown.iter().zip(new).all(|(shown, new)| {
                shown.likeness(new) == Some(Likeness::Exact)
                    && new.id().is_some_and(|id| {
                        !known(id) || shown.id().is_some_and(|stored| stored.same_entry(id))
                    })
            }))
}

/// Mints the ids of one property's lines.
pub(super) struct LineIds<'a>(EntryIds<'a>);

impl<'a> LineIds<'a> {
    pub(super) fn new(owner: &'a str) -> Self {
        Self(EntryIds::new(owner))
    }

    pub(super) fn mint(&mut self, logical: &str, line: &ContentLine) -> ContactEntryId {
        let id = self.0.mint(logical);
        if is_derived(line) { id.read_only() } else { id }
    }
}

/// The value is made of other properties, and "clients MUST NOT update the
/// property" (RFC 9554 section 4.4).
pub(super) fn is_derived(line: &ContentLine) -> bool {
    line.param("DERIVED")
        .any(|value| value.eq_ignore_ascii_case("true"))
}

/// How a line states its preference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Preference {
    /// `TYPE=PREF`.
    marked: bool,
    /// `PREF=1` to `PREF=100`.
    rank: Option<u8>,
}

impl Preference {
    fn of(line: &ContentLine) -> Self {
        Self {
            marked: has_type_primary(&line.params),
            rank: preference_ordinal(&line.params),
        }
    }

    /// 4.0 ranks with PREF; 2.1 and 3.0 mark with the type PREF.
    pub(super) fn primary(primary: bool, version: VCardVersion) -> Self {
        let ranks = version == VCardVersion::V4;
        Self {
            marked: primary && !ranks,
            rank: (primary && ranks).then_some(1),
        }
    }

    pub(super) fn params(self) -> String {
        let mut params = String::new();
        if let Some(rank) = self.rank {
            params.push_str(&format!(";PREF={rank}"));
        }
        if self.marked {
            params.push_str(";TYPE=PREF");
        }
        params
    }
}

/// Which of the lines read as the primary one.
fn read_primary(preferences: &[Preference]) -> Vec<bool> {
    let mut primary = preferences
        .iter()
        .map(|preference| preference.marked)
        .collect::<Vec<_>>();
    let ranks = preferences
        .iter()
        .map(|preference| preference.rank)
        .collect::<Vec<_>>();
    mark_lowest_preference_primary(&mut primary, &ranks, |primary| primary);
    primary
}

pub(super) trait Listed: ContactEntry + Clone {
    const PROPERTY: &'static str;
    const TYPE_FIELD: &'static str;

    /// The row a line shows, or `None` for a line that shows none.
    fn read(line: &ContentLine) -> Option<Self>;
    fn set_id(&mut self, id: ContactEntryId);
    fn kind(&self) -> Option<&str>;
    fn is_primary(&self) -> bool;
    fn primary_mut(&mut self) -> &mut bool;
    fn same_value(&self, other: &Self) -> bool;
    fn append(&self, lines: &mut LineWriter, preference: Preference)
    -> Result<(), VCardWriteError>;
    /// Whether the edit from `self` to `new` outdates the parameter `name`.
    fn outdates(&self, _new: &Self, _name: &str) -> bool {
        false
    }
    fn changes_country(&self, _new: &Self) -> bool {
        false
    }
    /// Write the line with a value that shows `new`. `kept` are the raw
    /// parameters that still hold, `added` the new ones.
    fn rewrite(
        &self,
        new: &Self,
        line: &ContentLine,
        head: Head<'_>,
        lines: &mut LineWriter,
    ) -> Result<(), VCardWriteError>;
}

/// The part of a rewritten line ahead of its value.
pub(super) struct Head<'a> {
    name: String,
    kept: Vec<(&'a str, &'a str)>,
    added: String,
}

impl<'a> Head<'a> {
    /// A head that adds no parameter.
    pub(super) fn new(name: String, kept: Vec<(&'a str, &'a str)>) -> Self {
        Self {
            name,
            kept,
            added: String::new(),
        }
    }

    /// Without the parameters named, which described the old value.
    pub(super) fn without(&self, stale: &[&str]) -> String {
        let mut head = self.name.clone();
        for (name, raw) in &self.kept {
            if !stale.contains(name) {
                head.push(';');
                head.push_str(raw);
            }
        }
        head + &self.added
    }
}

pub(super) const ENCODING: [&str; 2] = ["ENCODING", "CHARSET"];

pub(super) fn rewrite_text(
    field: &'static str,
    (old, new): (&str, &str),
    line: &ContentLine,
    head: &Head<'_>,
    lines: &mut LineWriter,
) -> Result<(), VCardWriteError> {
    if old == new {
        if line.is_quoted_printable() {
            return lines.text(&head.without(&ENCODING), field, &[&writable_text(old)]);
        }
        lines.line(&format!("{}:{}", head.without(&[]), line.value));
        return Ok(());
    }
    let is_uri = line
        .param("VALUE")
        .any(|value| value.eq_ignore_ascii_case("uri"));
    if is_uri && is_bare_uri(new) && !new.contains('\\') {
        lines.line(&format!("{}:{new}", head.without(&ENCODING)));
        return Ok(());
    }
    let head = head.without(&["ENCODING", "CHARSET", "VALUE", "MEDIATYPE"]);
    lines.text(&head, field, &[new])
}

impl Listed for ContactEmail {
    const PROPERTY: &'static str = "EMAIL";
    const TYPE_FIELD: &'static str = "email type";

    fn read(line: &ContentLine) -> Option<Self> {
        let value = line.text(&line.value);
        (!value.is_empty()).then(|| Self {
            id: None,
            value,
            kind: type_from_params(&line.params),
            is_primary: false,
        })
    }

    fn set_id(&mut self, id: ContactEntryId) {
        self.id = Some(id);
    }

    fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }

    fn is_primary(&self) -> bool {
        self.is_primary
    }

    fn primary_mut(&mut self) -> &mut bool {
        &mut self.is_primary
    }

    fn same_value(&self, other: &Self) -> bool {
        self.value == other.value
    }

    fn append(
        &self,
        lines: &mut LineWriter,
        preference: Preference,
    ) -> Result<(), VCardWriteError> {
        append_email(lines, self, preference)
    }

    fn rewrite(
        &self,
        new: &Self,
        line: &ContentLine,
        head: Head<'_>,
        lines: &mut LineWriter,
    ) -> Result<(), VCardWriteError> {
        rewrite_text("email", (&self.value, &new.value), line, &head, lines)
    }
}

impl Listed for ContactPhone {
    const PROPERTY: &'static str = "TEL";
    const TYPE_FIELD: &'static str = "phone type";

    fn read(line: &ContentLine) -> Option<Self> {
        let value = line.text(&line.value);
        (!value.is_empty()).then(|| Self {
            id: None,
            value,
            kind: type_from_params(&line.params),
            is_primary: false,
        })
    }

    fn set_id(&mut self, id: ContactEntryId) {
        self.id = Some(id);
    }

    fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }

    fn is_primary(&self) -> bool {
        self.is_primary
    }

    fn primary_mut(&mut self) -> &mut bool {
        &mut self.is_primary
    }

    fn same_value(&self, other: &Self) -> bool {
        self.value == other.value
    }

    fn append(
        &self,
        lines: &mut LineWriter,
        preference: Preference,
    ) -> Result<(), VCardWriteError> {
        append_phone(lines, self, preference)
    }

    fn rewrite(
        &self,
        new: &Self,
        line: &ContentLine,
        head: Head<'_>,
        lines: &mut LineWriter,
    ) -> Result<(), VCardWriteError> {
        rewrite_text("phone", (&self.value, &new.value), line, &head, lines)
    }
}

const STREET: usize = 2;
const COUNTRY: usize = 6;
/// RFC 9554 section 2.1 adds the parts of the street and of the locality after
/// the country.
const DETAILS: usize = COUNTRY + 1;
const SUBDISTRICT: usize = 14;
const DISTRICT: usize = 15;

impl Listed for ContactAddress {
    const PROPERTY: &'static str = "ADR";
    const TYPE_FIELD: &'static str = "address type";

    fn read(line: &ContentLine) -> Option<Self> {
        (!line.value.is_empty())
            .then(|| address_from_adr(&split_components(line), &line.params, false))
    }

    fn set_id(&mut self, id: ContactEntryId) {
        self.id = Some(id);
    }

    fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }

    fn is_primary(&self) -> bool {
        self.is_primary
    }

    fn primary_mut(&mut self) -> &mut bool {
        &mut self.is_primary
    }

    fn same_value(&self, other: &Self) -> bool {
        !AddressChange::between(self, other).place
    }

    fn append(
        &self,
        lines: &mut LineWriter,
        preference: Preference,
    ) -> Result<(), VCardWriteError> {
        append_address(lines, self, preference)
    }

    fn outdates(&self, new: &Self, name: &str) -> bool {
        let change = AddressChange::between(self, new);
        match name {
            "LABEL" | "GEO" => change.place,
            "TZ" => change.locality || change.region || change.country,
            // RFC 8605, the country as a code.
            "CC" => change.country,
            _ => false,
        }
    }

    fn changes_country(&self, new: &Self) -> bool {
        self.country != new.country
    }

    fn rewrite(
        &self,
        new: &Self,
        line: &ContentLine,
        head: Head<'_>,
        lines: &mut LineWriter,
    ) -> Result<(), VCardWriteError> {
        if self.same_value(new) && !line.is_quoted_printable() {
            lines.line(&format!("{}:{}", head.without(&[]), line.value));
            return Ok(());
        }
        let mut parts = components(line, lines.version, DETAILS);
        for (index, old, new) in [
            (3, &self.locality, &new.locality),
            (4, &self.region, &new.region),
            (5, &self.postal_code, &new.postal_code),
            (COUNTRY, &self.country, &new.country),
        ] {
            if old != new {
                parts[index] = Component::new(new.clone().unwrap_or_default());
            }
        }
        if self.locality != new.locality {
            for index in [SUBDISTRICT, DISTRICT] {
                if let Some(part) = parts.get_mut(index) {
                    *part = Component::default();
                }
            }
        }
        if self.street != new.street {
            edit_street(&mut parts, &new.street);
            // Readers "SHOULD ignore the street component" when any of these
            // is there, and would not show the street the user typed.
            parts.truncate(DETAILS);
        }
        append_components(lines, &head.without(&ENCODING), "address", &parts)
    }
}

/// The lines a component of the street shows.
fn street_lines(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n').filter(|line| !line.is_empty())
}

/// Put the new lines into the po box, extended and street components the old
/// ones came from. The reader shows the three in that order, so where the
/// lines no longer follow it they all go into the street.
fn edit_street(parts: &mut [Component], new: &[String]) {
    let (slots, old): (Vec<_>, Vec<_>) = parts[..=STREET]
        .iter()
        .enumerate()
        .flat_map(|(slot, part)| street_lines(&part.text).map(move |line| (slot, line.to_string())))
        .unzip();
    let mut to = pair_lines(&old, new)
        .into_iter()
        .map(|pair| pair.map_or(STREET, |index| slots[index]))
        .collect::<Vec<_>>();
    if !to.is_sorted() {
        to.fill(STREET);
    }
    for (slot, part) in parts[..=STREET].iter_mut().enumerate() {
        let lines = to
            .iter()
            .zip(new)
            .filter(|(to, _)| **to == slot)
            .map(|(_, line)| line.as_str())
            .collect::<Vec<_>>();
        if !street_lines(&part.text).eq(lines.iter().copied()) {
            *part = Component::new(lines.join("\n"));
        }
    }
}

/// The lines of the card by their group. `item1.EMAIL` and `item1.X-ABLabel`
/// are how Apple's clients hang a label of the user's own on a value, and
/// `X-ABADR` a country code on an address. The shared card shows neither.
pub(super) struct Groups {
    /// The lines of each group that such a line can be about.
    members: HashMap<String, usize>,
    /// The groups with a country code.
    coded: HashSet<String>,
    unlabelled: HashSet<String>,
    without_country: HashSet<String>,
}

fn is_companion(line: &str) -> bool {
    property_is(line, "X-ABLABEL") || property_is(line, "X-ABADR")
}

impl Groups {
    pub(super) fn new(groups: &[LineGroup<'_>]) -> Self {
        let mut members = HashMap::new();
        let mut coded = HashSet::new();
        for group in groups.iter().filter(|group| !group.nested) {
            let Some(name) = line_group_prefix(&group.logical).map(str::to_ascii_lowercase) else {
                continue;
            };
            if property_is(&group.logical, "X-ABADR") {
                coded.insert(name);
            } else if !is_companion(&group.logical) {
                *members.entry(name).or_default() += 1;
            }
        }
        Self {
            members,
            coded,
            unlabelled: HashSet::new(),
            without_country: HashSet::new(),
        }
    }

    /// A line of the group goes, or leaves it.
    fn leave(&mut self, name: &str) {
        if let Some(count) = self.members.get_mut(name) {
            *count = count.saturating_sub(1);
        }
    }

    /// Whether the edit leaves the line with nothing to be about. `emptied`
    /// are the groups that lost their last line to it.
    pub(super) fn drops(&self, group: &LineGroup<'_>, emptied: &HashSet<String>) -> bool {
        let line = &group.logical;
        if group.nested || !is_companion(line) {
            return false;
        }
        let Some(name) = line_group_prefix(line).map(str::to_ascii_lowercase) else {
            return false;
        };
        emptied.contains(&name)
            || if property_is(line, "X-ABLABEL") {
                self.unlabelled.contains(&name)
            } else {
                self.without_country.contains(&name)
            }
    }
}

/// The groups that had a line, and have none after the lines that go (`goes`)
/// are replaced with `written`. Every property counts, whoever edits it.
pub(super) fn emptied(groups: &[LineGroup<'_>], goes: &[bool], written: &str) -> HashSet<String> {
    let name = |group: &LineGroup<'_>| {
        (!group.nested && !is_companion(&group.logical))
            .then(|| line_group_prefix(&group.logical).map(str::to_ascii_lowercase))
            .flatten()
    };
    let mut emptied = HashSet::new();
    let mut left = logical_line_groups(written)
        .filter_map(|group| name(&group))
        .collect::<HashSet<_>>();
    for (group, goes) in groups.iter().zip(goes) {
        if let Some(name) = name(group) {
            if *goes { &mut emptied } else { &mut left }.insert(name);
        }
    }
    emptied.retain(|name| !left.contains(name));
    emptied
}

/// What a submitted list does to the card.
pub(super) struct ListEdit {
    /// The lines that go, by their index in the card.
    pub(super) replaced: HashSet<usize>,
    /// The lines that take their place.
    pub(super) out: String,
}

struct Row<'a, T> {
    index: usize,
    group: &'a LineGroup<'a>,
    line: ContentLine,
    preference: Preference,
    shown: T,
}

/// The rows of `T` the reader shows, each with its line. `None` leaves the
/// lines as they are.
pub(super) fn edit_list<'a, T: Listed>(
    groups: &'a [LineGroup<'a>],
    owner: &str,
    new: Option<&[T]>,
    version: VCardVersion,
    companions: &mut Groups,
) -> Result<Option<ListEdit>, VCardWriteError> {
    let Some(new) = new else {
        return Ok(None);
    };
    let mut ids = LineIds::new(owner);
    let rows = groups
        .iter()
        .enumerate()
        .filter(|(_, group)| !group.nested && property_is(&group.logical, T::PROPERTY))
        .filter_map(|(index, group)| {
            let line = read_line(&group.logical, version)?;
            let shown = read_row(&group.logical, &line, &mut ids)?;
            Some(Row {
                index,
                group,
                preference: Preference::of(&line),
                line,
                shown,
            })
        })
        .collect::<Vec<Row<'_, T>>>();
    let mut shown = rows.iter().map(|row| row.shown.clone()).collect::<Vec<_>>();
    let stored = rows.iter().map(|row| row.preference).collect::<Vec<_>>();
    for (row, primary) in shown.iter_mut().zip(read_primary(&stored)) {
        *row.primary_mut() = primary;
    }
    if restates(&shown, new) {
        return Ok(None);
    }
    let read_only = |index: usize| shown[index].id().is_some_and(ContactEntryId::is_read_only);

    // The rows to write, each with the line it edits. A read-only line stays
    // where it is, and what the user made of it is written beside it.
    let mut kept = Vec::new();
    let mut written: Vec<(&T, Option<usize>)> = Vec::new();
    let pairs = pair(&shown, new);
    for (row, pair) in new.iter().zip(&pairs) {
        match *pair {
            Some(index) if read_only(index) => {
                let was = &shown[index];
                if was.same_value(row)
                    && was.kind() == row.kind()
                    && (was.is_primary() || !row.is_primary())
                {
                    kept.push((index, row.is_primary()));
                } else {
                    written.push((row, None));
                }
            }
            pair => written.push((row, pair)),
        }
    }

    let fixed = (0..rows.len())
        .filter(|index| read_only(*index))
        .collect::<Vec<_>>();
    let wanted = written
        .iter()
        .map(|(row, _)| row.is_primary())
        .collect::<Vec<_>>();
    // Whether the lines written with `preferences` read back as submitted.
    let reads_back = |preferences: &[Preference]| {
        let all = preferences
            .iter()
            .copied()
            .chain(fixed.iter().map(|index| stored[*index]))
            .collect::<Vec<_>>();
        let read = read_primary(&all);
        let (read, read_fixed) = read.split_at(preferences.len());
        read == wanted
            && kept.iter().all(|(index, primary)| {
                fixed
                    .iter()
                    .position(|fixed| fixed == index)
                    .map(|at| read_fixed[at])
                    == Some(*primary)
            })
    };
    let mut preferences = written
        .iter()
        .map(|(_, pair)| pair.map(|index| stored[index]).unwrap_or_default())
        .collect::<Vec<_>>();
    if !reads_back(&preferences) {
        let ranks = preferences
            .iter()
            .map(|preference| preference.rank)
            .collect::<Vec<_>>();
        preferences = if version == VCardVersion::V4 {
            // A line that stays primary sets the rank the others share.
            let lead = kept
                .iter()
                .filter(|(_, primary)| *primary)
                .filter_map(|(index, _)| stored[*index].rank)
                .min();
            rerank(&ranks, &wanted, lead)
                .into_iter()
                .map(|rank| Preference {
                    marked: false,
                    rank,
                })
                .collect()
        } else {
            wanted
                .iter()
                .map(|primary| Preference::primary(*primary, version))
                .collect()
        };
        if !reads_back(&preferences) {
            return Err(VCardWriteError {
                field: T::TYPE_FIELD,
                reason: "is preferred through a derived property, which cannot be changed",
            });
        }
    }

    // The groups whose country code still fits an address in them.
    let same_country = rows
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            read_only(*index)
                || pairs
                    .iter()
                    .position(|pair| *pair == Some(*index))
                    .is_some_and(|at| {
                        // A relabelled one leaves a group it shares.
                        !shown[*index].changes_country(&new[at])
                            && shown[*index].kind() == new[at].kind()
                    })
        })
        .filter_map(|(_, row)| line_group_prefix(&row.group.logical))
        .map(str::to_ascii_lowercase)
        .collect::<HashSet<_>>();

    let mut lines = LineWriter::new(version);
    for ((row, pair), preference) in written.into_iter().zip(preferences) {
        let Some(index) = pair else {
            row.append(&mut lines, preference)?;
            continue;
        };
        let (old, was) = (&rows[index], &shown[index]);
        let relabelled = was.kind() != row.kind();
        if !relabelled && was.same_value(row) && preference == old.preference && !old.group.dangling
        {
            old.group.push_verbatim(&mut lines.out);
            continue;
        }
        let mut name = T::PROPERTY.to_string();
        if let Some(prefix) = line_group_prefix(&old.group.logical) {
            let group = prefix.to_ascii_lowercase();
            let shared = companions
                .members
                .get(&group)
                .is_some_and(|count| *count > 1);
            let moved = was.changes_country(row) && companions.coded.contains(&group);
            if (relabelled && shared) || (moved && same_country.contains(&group)) {
                // The label or the country is another value's too.
                companions.leave(&group);
            } else {
                name = format!("{prefix}.{name}");
                if relabelled {
                    // Apple's clients show it in place of the TYPE.
                    companions.unlabelled.insert(group.clone());
                }
                if moved {
                    companions.without_country.insert(group);
                }
            }
        }
        let unmarks = old.preference.marked && !preference.marked;
        let retypes = relabelled || unmarks;
        let reranks = old.preference.rank != preference.rank;
        let kept = old
            .line
            .raw_params(&old.group.logical)
            .filter(|(name, _)| match *name {
                "TYPE" => !retypes,
                "PREF" => !reranks,
                name => !was.outdates(row, name),
            })
            .collect::<Vec<_>>();
        let mut added = if retypes {
            type_param(T::TYPE_FIELD, row.kind(), version)?
        } else {
            String::new()
        };
        added.push_str(
            &Preference {
                marked: preference.marked && (retypes || !old.preference.marked),
                rank: preference.rank.filter(|_| reranks),
            }
            .params(),
        );
        let head = Head { name, kept, added };
        was.rewrite(row, &old.line, head, &mut lines)?;
    }

    let mut replaced = HashSet::new();
    for (index, row) in rows.iter().enumerate() {
        if read_only(index) {
            continue;
        }
        replaced.insert(row.index);
        if !pairs.contains(&Some(index))
            && let Some(prefix) = line_group_prefix(&row.group.logical)
        {
            companions.leave(&prefix.to_ascii_lowercase());
        }
    }
    Ok(Some(ListEdit {
        replaced,
        out: lines.out,
    }))
}

/// The row of a line, with its id and without its preference, which depends
/// on the lines beside it.
pub(super) fn read_row<T: Listed>(
    logical: &str,
    line: &ContentLine,
    ids: &mut LineIds<'_>,
) -> Option<T> {
    let mut row = T::read(line)?;
    row.set_id(ids.mint(logical, line));
    Some(row)
}

#[cfg(test)]
mod tests {
    use super::super::{contact_from_vcard, vcard_from_patch};
    use bifrost_types::{ContactCard, ContactPatch};

    fn read(source: &str) -> ContactCard {
        contact_from_vcard("/ab/1.vcf".into(), None, None, source).expect("card")
    }

    /// Edit the card as a form does, check that the edit reads back, and
    /// return its lines but the frame, unfolded.
    fn edit(version: &str, body: &str, change: impl Fn(&mut ContactCard)) -> Vec<String> {
        let source =
            format!("BEGIN:VCARD\r\nVERSION:{version}\r\nFN:Ada\r\n{body}\r\nEND:VCARD\r\n");
        let current = read(&source);
        let mut form = current.clone();
        change(&mut form);
        let patch = ContactPatch {
            emails: Some(form.emails.clone()),
            phones: Some(form.phones.clone()),
            addresses: Some(form.addresses.clone()),
            ..ContactPatch::default()
        };
        let written = vcard_from_patch(&current, &source, &patch)
            .expect("writable")
            .unwrap_or_else(|| source.clone());
        let mut again = read(&written);
        for card in [&mut form, &mut again] {
            card.emails.iter_mut().for_each(|row| row.id = None);
            card.phones.iter_mut().for_each(|row| row.id = None);
            card.addresses.iter_mut().for_each(|row| row.id = None);
        }
        assert_eq!(again.emails, form.emails, "{written}");
        assert_eq!(again.phones, form.phones, "{written}");
        assert_eq!(again.addresses, form.addresses, "{written}");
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

    #[test]
    fn an_unchanged_list_leaves_its_lines() {
        let body = "item1.EMAIL;type=INTERNET;PREF=3:a@x\r\nNOTE:x\r\nTEL;VALUE=uri:tel:+1;ext=5\r\nADR;LABEL=\"1 High St\":;;1 High St;Oslo;;;";
        for change in [
            |_: &mut ContactCard| {},
            // A caller without ids.
            |card: &mut ContactCard| {
                card.emails[0].id = None;
                card.phones[0].id = None;
                card.addresses[0].id = None;
            },
        ] {
            assert_eq!(edit("4.0", body, change).join("\r\n"), body);
        }
    }

    /// A listing can come from another spelling of the URL and of the lines
    /// than the fetch the update reads.
    #[test]
    fn a_contact_read_another_way_saves_back_unchanged() {
        let read = |url: &str, source: &str| {
            contact_from_vcard(url.into(), None, None, source).expect("card")
        };
        let body = "EMAIL:a@x\r\nEMAIL;TYPE=home:b@x\r\nTEL:1\r\nTEL:1\r\nADR:;;Main;Oslo;;;\r\n\
                    ORG:Acme\r\nTITLE:Boss\r\nTITLE;DERIVED=true:Chair\r\nNOTE:one\r\nNOTE:two";
        let stored = format!("BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\n{body}\r\nEND:VCARD\r\n");
        let current = read("https://dav.test/ab/a@b.vcf", &stored);
        let alias = read("https://DAV.test:443/ab/a%40b.vcf", &stored);
        assert_eq!(alias.emails, current.emails);
        assert_eq!(alias.notes, current.notes);

        let converted = stored.replace("VERSION:4.0", "VERSION:3.0");
        let mut listed = converted;
        for name in ["EMAIL", "TEL", "ADR", "ORG", "TITLE", "NOTE"] {
            listed = listed.replace(&format!("\r\n{name}"), &format!("\r\n{name};X-SERVER=1"));
        }
        let shown = read("https://dav.test/ab/a@b.vcf", &listed);
        assert_ne!(shown.emails[0].id, current.emails[0].id);
        let patch = ContactPatch {
            display_name: Some(shown.display_name),
            emails: Some(shown.emails),
            phones: Some(shown.phones),
            organizations: Some(shown.organizations),
            addresses: Some(shown.addresses),
            notes: shown.notes.map(bifrost_types::ContactNoteEdit::Set),
            ..ContactPatch::default()
        };
        assert_eq!(vcard_from_patch(&current, &stored, &patch), Ok(None));
    }

    #[test]
    fn an_edit_keeps_the_parameters_of_its_line_and_the_other_lines() {
        let a = "EMAIL;TYPE=WORK,x-Lab;PREF=2;X-A=\"b;c:d\":a@x";
        let b = "EMAIL;TYPE=HOME;PREF=7;ALTID=1:b\\,@x";
        let body = format!("{a}\r\n{b}");
        assert_eq!(
            edit("4.0", &body, |card| card.emails[0].value = "c@x".into()),
            ["EMAIL;TYPE=WORK,x-Lab;PREF=2;X-A=\"b;c:d\":c@x", b]
        );
        assert_eq!(
            edit("4.0", &body, |card| card.emails[1].kind =
                Some("lab".into())),
            [a, "EMAIL;PREF=7;ALTID=1;TYPE=lab:b\\,@x"]
        );
        // The other rank follows the new primary, and stands where it can.
        assert_eq!(
            edit("4.0", &body, |card| {
                card.emails[0].is_primary = false;
                card.emails[1].is_primary = true;
            }),
            [a, "EMAIL;TYPE=HOME;ALTID=1;PREF=1:b\\,@x"]
        );
        // A new row takes nothing over.
        assert_eq!(
            edit("4.0", &body, |card| {
                card.emails[0].id = None;
                card.emails.swap(0, 1);
            }),
            [b, "EMAIL;TYPE=work;TYPE=x-lab;PREF=1:a@x"]
        );
        assert_eq!(
            edit("3.0", "EMAIL;TYPE=HOME,PREF:a@x\r\nEMAIL:b@x", |card| {
                card.emails[0].is_primary = false;
                card.emails[1].is_primary = true;
            }),
            ["EMAIL;TYPE=home:a@x", "EMAIL;TYPE=PREF:b@x"]
        );
    }

    #[test]
    fn a_number_stays_a_uri_while_it_is_one() {
        let body = "TEL;VALUE=uri;MEDIATYPE=x/y;TYPE=cell:tel:+1;ext=5";
        for (new, expected) in [
            (
                "tel:+2;ext=5",
                "TEL;VALUE=uri;MEDIATYPE=x/y;TYPE=cell:tel:+2;ext=5",
            ),
            ("+2", "TEL;TYPE=cell:+2"),
        ] {
            assert_eq!(
                edit("4.0", body, |card| card.phones[0].value = new.into()),
                [expected]
            );
        }
        let encoded = "TEL;X-A=1;ENCODING=QUOTED-PRINTABLE;CHARSET=ISO-8859-1:=E5";
        assert_eq!(
            edit("2.1", encoded, |card| card.phones[0].is_primary = true),
            ["TEL;X-A=1;TYPE=PREF;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:=C3=A5"]
        );
    }

    /// The label of an Apple client belongs to one value.
    #[test]
    fn a_group_follows_its_own_entry() {
        let plain = "EMAIL:a@x";
        let labelled = "item1.EMAIL;TYPE=INTERNET:b@x";
        let label = "item1.X-ABLabel:Payroll";
        let body = format!("{plain}\r\n{labelled}\r\n{label}");
        assert_eq!(
            edit("3.0", &body, |card| card.emails[0].value = "c@x".into()),
            [label, "EMAIL:c@x", labelled]
        );
        assert_eq!(
            edit("3.0", &body, |card| card.emails[1].value = "c@x".into()),
            [label, plain, "item1.EMAIL;TYPE=INTERNET:c@x"]
        );
        assert_eq!(
            edit("3.0", &body, |card| card.emails.swap(0, 1)),
            [label, labelled, plain]
        );
        // It goes with its value, and with the label the user replaced.
        assert_eq!(
            edit("3.0", &body, |card| {
                card.emails.pop();
            }),
            [plain]
        );
        assert_eq!(
            edit("3.0", &body, |card| card.emails[1].kind =
                Some("home".into())),
            [plain, "item1.EMAIL;TYPE=home:b@x"]
        );
        // Another value of the group still needs it.
        let shared = format!("{body}\r\nITEM1.TEL:1");
        assert_eq!(
            edit("3.0", &shared, |card| card.emails[1].kind =
                Some("home".into())),
            [label, "ITEM1.TEL:1", plain, "EMAIL;TYPE=home:b@x"]
        );
        // One that hung on nothing before is not the edit's to remove.
        assert_eq!(
            edit("3.0", "EMAIL:a@x\r\nitem9.X-ABLabel:x", |card| card
                .emails
                .clear()),
            ["item9.X-ABLabel:x"]
        );
    }

    #[test]
    fn an_address_keeps_the_parts_the_edit_did_not_touch() {
        let head = "ADR;LABEL=\"x\";GEO=\"geo:1,2\";TZ=Europe/Oslo;CC=NO;X-A=1";
        let body = format!(
            "item1.{head}:Box 1;Suite 4;1 High St,Rear;Oslo;;0150;Norway;;;;1;High St;;;;Grunerlokka;;\r\nitem1.X-ABADR:no\r\nitem1.X-ABLabel:Hut"
        );
        let tail = ";;;;1;High St;;;;Grunerlokka;;";
        for (change, expected) in [
            (
                (|card| card.addresses[0].postal_code = Some("0151".into()))
                    as fn(&mut ContactCard),
                vec![
                    "item1.X-ABADR:no".to_string(),
                    "item1.X-ABLabel:Hut".to_string(),
                    format!("item1.ADR;TZ=Europe/Oslo;CC=NO;X-A=1:Box 1;Suite 4;1 High St,Rear;Oslo;;0151;Norway{tail}"),
                ],
            ),
            (
                |card| card.addresses[0].locality = Some("Bergen".into()),
                vec![
                    "item1.X-ABADR:no".to_string(),
                    "item1.X-ABLabel:Hut".to_string(),
                    "item1.ADR;CC=NO;X-A=1:Box 1;Suite 4;1 High St,Rear;Bergen;;0150;Norway;;;;1;High St;;;;;;".to_string(),
                ],
            ),
            (
                |card| card.addresses[0].country = None,
                vec![
                    "item1.X-ABLabel:Hut".to_string(),
                    format!("item1.ADR;X-A=1:Box 1;Suite 4;1 High St,Rear;Oslo;;0150;{tail}"),
                ],
            ),
            (
                |card| card.addresses[0].street[1] = "Suite 5".into(),
                vec![
                    "item1.X-ABADR:no".to_string(),
                    "item1.X-ABLabel:Hut".to_string(),
                    "item1.ADR;TZ=Europe/Oslo;CC=NO;X-A=1:Box 1;Suite 5;1 High St,Rear;Oslo;;0150;Norway".to_string(),
                ],
            ),
            // Ahead of the po box there is no slot, and the order is shown.
            (
                |card| card.addresses[0].street.insert(0, "Attn: Ada".into()),
                vec![
                    "item1.X-ABADR:no".to_string(),
                    "item1.X-ABLabel:Hut".to_string(),
                    "item1.ADR;TZ=Europe/Oslo;CC=NO;X-A=1:;;Attn: Ada\\nBox 1\\nSuite 4\\n1 High St\\,Rear;Oslo;;0150;Norway".to_string(),
                ],
            ),
        ] {
            assert_eq!(edit("4.0", &body, change), expected);
        }
    }

    #[test]
    fn a_country_code_goes_with_the_last_address_it_fits() {
        let body = "item1.ADR:;;Main;Oslo;;;Norway\r\nitem1.ADR:;;High;Bergen;;;Norway\r\nitem1.X-ABADR:no\r\nitem1.TEL:1";
        let sweden = |card: &mut ContactCard, index: usize| {
            card.addresses[index].country = Some("Sweden".into());
        };
        assert_eq!(
            edit("3.0", body, |card| {
                sweden(card, 0);
                card.addresses.pop();
            }),
            ["item1.TEL:1", "item1.ADR:;;Main;Oslo;;;Sweden"]
        );
        assert_eq!(
            edit("3.0", body, |card| {
                sweden(card, 0);
                sweden(card, 1);
            }),
            [
                "item1.TEL:1",
                "item1.ADR:;;Main;Oslo;;;Sweden",
                "item1.ADR:;;High;Bergen;;;Sweden"
            ]
        );
        assert_eq!(
            edit("3.0", body, |card| sweden(card, 0)),
            [
                "item1.X-ABADR:no",
                "item1.TEL:1",
                "ADR:;;Main;Oslo;;;Sweden",
                "item1.ADR:;;High;Bergen;;;Norway"
            ]
        );
    }

    #[test]
    fn a_label_stays_when_there_is_no_country_code() {
        let body = "item1.X-ABLabel:Depot\r\nitem1.ADR:;;Main;Oslo;;;Norway\r\nitem1.ADR:;;High;Bergen;;;Norway";
        assert_eq!(
            edit("3.0", body, |card| {
                card.addresses[0].country = Some("Sweden".into());
            }),
            [
                "item1.X-ABLabel:Depot",
                "item1.ADR:;;Main;Oslo;;;Sweden",
                "item1.ADR:;;High;Bergen;;;Norway"
            ]
        );
    }

    #[test]
    fn a_derived_line_is_never_written() {
        let derived = "TEL;DERIVED=TRUE;PREF=2:1";
        let body = format!("{derived}\r\nTEL:2");
        assert!(
            read(&format!("BEGIN:VCARD\r\n{body}\r\nEND:VCARD\r\n")).phones[0]
                .id
                .as_ref()
                .is_some_and(super::ContactEntryId::is_read_only)
        );
        assert_eq!(
            edit("4.0", &body, |card| {
                card.phones[0].is_primary = false;
                card.phones[1].is_primary = true;
            }),
            [derived, "TEL;PREF=1:2"]
        );
        // One that stays primary shares its rank.
        assert_eq!(
            edit("4.0", &body, |card| card.phones[1].is_primary = true),
            [derived, "TEL;PREF=2:2"]
        );
        // Nothing outranks 1.
        let source = "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:A\r\nTEL;DERIVED=true;PREF=1:1\r\nTEL:2\r\nEND:VCARD\r\n";
        let current = read(source);
        let mut phones = current.phones.clone();
        phones[0].is_primary = false;
        phones[1].is_primary = true;
        let patch = |phones| ContactPatch {
            phones: Some(phones),
            ..ContactPatch::default()
        };
        assert!(vcard_from_patch(&current, source, &patch(phones)).is_err());
        // Removing it or changing it leaves it.
        let mut changed = current.phones[0].clone();
        changed.value = "3".into();
        changed.is_primary = false;
        let written = vcard_from_patch(&current, source, &patch(vec![changed]))
            .expect("written")
            .expect("changed");
        assert!(
            written.contains("TEL;DERIVED=true;PREF=1:1\r\nTEL:3\r\n"),
            "{written}"
        );
    }
}
