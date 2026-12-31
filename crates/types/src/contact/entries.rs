//! Which stored entry each row of a submitted contact list edits.
//!
//! The shared rows hold less than the servers do: a phone number has one label
//! here and several there, and an email can carry a name or a client's own
//! label. A user who corrects a number expects the rest of it to stay, and one
//! who deletes a number and adds another expects nothing of the old one on the
//! new. Both send the same visible rows, so a read gives each row a
//! [`ContactEntryId`], and a row sent back with it is an edit of that entry.
//! The rules are the same for every provider; each keeps its own wire form.

use std::collections::HashMap;

use super::{ContactAddress, ContactEmail, ContactOrganization, ContactPhone};

/// Names one stored entry of a contact's list: an email, a phone, an address,
/// an organization or a note.
///
/// Opaque. Keep it on the row when the user edits the row, and leave it `None`
/// on a row the user adds. A create ignores it, so rows can be copied into
/// another contact.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContactEntryId(String);

impl From<String> for ContactEntryId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl ContactEntryId {
    /// The id of the entry that `identity` names. The parts have to tell it
    /// from every entry of every other contact.
    #[must_use]
    pub fn new(identity: &[&str]) -> Self {
        Self(format!("w{:016x}", hash(identity)))
    }

    /// Marks an entry no update can change or remove.
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.0 = format!("r{}", self.0.strip_prefix(['r', 'w']).unwrap_or(&self.0));
        self
    }

    /// Adds what the reader showed, for an edit whose meaning depends on it.
    #[must_use]
    pub fn observing(mut self, shown: &[&str]) -> Self {
        self.0.push_str(&format!("-{:016x}", hash(shown)));
        self
    }

    /// The text form, for a consumer that stores rows.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True for an entry the contact shows but does not own, such as an email
    /// from a linked Google profile. A list sent without it leaves it, and a
    /// changed value is stored as an entry of the contact beside it, so a form
    /// can lock the row.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.0.starts_with('r')
    }

    /// Whether both name one entry, whatever each read showed of it.
    #[must_use]
    pub fn same_entry(&self, other: &Self) -> bool {
        self.token() == other.token()
    }

    /// Whether the read that gave this id showed `shown` at `position` among
    /// the [`observing`](Self::observing) calls. `None` when it says nothing.
    #[must_use]
    pub fn observed(&self, position: usize, shown: &[&str]) -> Option<bool> {
        let seen = self.0.split('-').nth(position.checked_add(1)?)?;
        Some(seen == format!("{:016x}", hash(shown)))
    }

    fn token(&self) -> &str {
        let token = self.0.split('-').next().unwrap_or_default();
        token.strip_prefix(['r', 'w']).unwrap_or(token)
    }
}

/// FNV-1a. Consumers store ids, so the hash cannot depend on the process or
/// the compiler, nor on the size of a `usize`. The lengths keep the parts apart.
fn hash(parts: &[&str]) -> u64 {
    let mut state = 0xcbf2_9ce4_8422_2325_u64;
    let mut write = |bytes: &[u8]| {
        for byte in bytes {
            state = (state ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
        }
    };
    for part in parts {
        write(&(part.len() as u64).to_le_bytes());
        write(part.as_bytes());
    }
    state
}

/// Mints ids from the stored text of entries that have none of their own. The
/// position is no part of it, since a server can answer in any order; entries
/// with the same text are told apart by count alone.
#[derive(Debug)]
pub struct EntryIds<'a> {
    owner: &'a str,
    seen: HashMap<u64, usize>,
}

impl<'a> EntryIds<'a> {
    /// `owner` names the contact.
    #[must_use]
    pub fn new(owner: &'a str) -> Self {
        Self {
            owner,
            seen: HashMap::new(),
        }
    }

    #[must_use]
    pub fn mint(&mut self, stored: &str) -> ContactEntryId {
        let count = self.seen.entry(hash(&[stored])).or_default();
        let id = ContactEntryId::new(&[self.owner, stored, &count.to_string()]);
        *count += 1;
        id
    }
}

/// How much of a stored row a submitted one still shows, closest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Likeness {
    /// Everything.
    Exact,
    /// The value and the label.
    Labelled,
    /// The value alone.
    Value,
}

impl Likeness {
    fn of(value: bool, label: bool, primary: bool) -> Option<Self> {
        value.then_some(match (label, primary) {
            (true, true) => Self::Exact,
            (true, false) => Self::Labelled,
            _ => Self::Value,
        })
    }
}

/// A row of a contact's list.
pub trait ContactEntry {
    fn id(&self) -> Option<&ContactEntryId>;
    /// `None` when the two rows hold different values.
    fn likeness(&self, other: &Self) -> Option<Likeness>;
    /// Whether `sent` asks for nothing this stored row doesn't show already,
    /// when its id is one the server's text has moved on from.
    fn restated_by(&self, sent: &Self) -> bool {
        self.likeness(sent) == Some(Likeness::Exact)
    }
}

impl ContactEntry for ContactEmail {
    fn id(&self) -> Option<&ContactEntryId> {
        self.id.as_ref()
    }

    fn likeness(&self, other: &Self) -> Option<Likeness> {
        Likeness::of(
            self.value == other.value,
            self.kind == other.kind,
            self.is_primary == other.is_primary,
        )
    }
}

impl ContactEntry for ContactPhone {
    fn id(&self) -> Option<&ContactEntryId> {
        self.id.as_ref()
    }

    fn likeness(&self, other: &Self) -> Option<Likeness> {
        Likeness::of(
            self.value == other.value,
            self.kind == other.kind,
            self.is_primary == other.is_primary,
        )
    }
}

impl ContactEntry for ContactAddress {
    fn id(&self) -> Option<&ContactEntryId> {
        self.id.as_ref()
    }

    fn likeness(&self, other: &Self) -> Option<Likeness> {
        let parts = parts(self) == parts(other);
        let same = Likeness::of(
            parts && self.formatted == other.formatted,
            self.kind == other.kind,
            self.is_primary == other.is_primary,
        );
        // A server can compose the text again from the same parts.
        same.or_else(|| (parts && has_parts(self)).then_some(Likeness::Value))
    }

    /// An edit of the parts drops the text composed of the old ones, and People
    /// composes a new one, which the same update made again does not hold.
    fn restated_by(&self, sent: &Self) -> bool {
        self.likeness(sent) == Some(Likeness::Exact)
            || (sent.formatted.is_none()
                && has_parts(self)
                && parts(self) == parts(sent)
                && self.kind == sent.kind
                && self.is_primary == sent.is_primary)
    }
}

impl ContactEntry for ContactOrganization {
    fn id(&self) -> Option<&ContactEntryId> {
        self.id.as_ref()
    }

    fn likeness(&self, other: &Self) -> Option<Likeness> {
        Likeness::of(
            self.company == other.company && self.units == other.units && self.title == other.title,
            true,
            true,
        )
    }
}

/// Adds a violation naming every row with more than one unit, for a provider
/// that stores a single department, as Google and Graph do. Refusing beats
/// dropping one: a user who copies a contact expects every division to arrive.
/// An empty unit names none and doesn't count, so store the first filled one.
pub fn check_departments(
    rows: &[ContactOrganization],
    violations: &mut Vec<crate::FieldViolation>,
) {
    let indices: Vec<_> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            (row.units.iter().filter(|unit| !unit.is_empty()).count() > 1).then_some(index)
        })
        .collect();
    if indices.is_empty() {
        return;
    }
    violations.push(crate::FieldViolation::items(
        crate::PayloadField::Organizations,
        indices,
        crate::FieldConstraint::MaxItems {
            slot: Some(crate::ContactSlot::Department),
            max: 1,
        },
    ));
}

/// Whether the submitted rows change nothing. `ordered` says that the provider
/// keeps an order of its own.
///
/// Rows equal but for their ids are an edit: the user can have exchanged two
/// values. In a list without a single id they are not. Its sender knows no ids,
/// and what it did not know of is better kept than lost.
///
/// An id that names nothing here can't ask for more than its row says. The
/// server's text moves on when this same update was made before, and between a
/// listing and the read an update makes, so a list whose every row is shown
/// already is unchanged then too. Without that, two rows edited to the same
/// value would be written again as new entries, without their hidden details.
#[must_use]
pub fn unchanged<T: ContactEntry>(stored: &[T], new: &[T], ordered: bool) -> bool {
    fn take<T>(left: &mut Vec<&T>, matches: impl Fn(&T) -> bool) -> bool {
        let Some(at) = left.iter().position(|entry| matches(entry)) else {
            return false;
        };
        left.swap_remove(at);
        true
    }

    if stored.len() != new.len() {
        return false;
    }
    let without_ids = new.iter().all(|row| row.id().is_none());
    let unknown = |row: &T| {
        row.id()
            .is_some_and(|id| !stored.iter().any(|entry| same_id(entry.id(), Some(id))))
    };
    let same = |stored: &T, new: &T| {
        (without_ids || same_id(stored.id(), new.id()))
            && stored.likeness(new) == Some(Likeness::Exact)
    };
    if ordered {
        return stored
            .iter()
            .zip(new)
            .all(|(stored, new)| same(stored, new) || (unknown(new) && stored.restated_by(new)));
    }

    // Reserve named entries first. Among outdated ids, match exact rows
    // before allowing a server-composed address. Otherwise a row without
    // formatted text can take the only match for one with explicit text,
    // and retrying the save can replace both entries and lose their details.
    let mut left = stored.iter().collect::<Vec<_>>();
    let mut loose = Vec::new();
    for row in new {
        if unknown(row) {
            loose.push(row);
        } else if !take(&mut left, |entry| same(entry, row)) {
            return false;
        }
    }
    loose.retain(|row| {
        !take(&mut left, |entry| {
            entry.likeness(row) == Some(Likeness::Exact) && entry.restated_by(row)
        })
    });
    loose
        .into_iter()
        .all(|row| take(&mut left, |entry| entry.restated_by(row)))
}

fn same_id(a: Option<&ContactEntryId>, b: Option<&ContactEntryId>) -> bool {
    a.zip(b).is_some_and(|(a, b)| a.same_entry(b))
}

/// For each submitted row, the index of the stored one it edits, or `None` for
/// a new entry. A stored row nobody names is removed.
///
/// A row without an id is new, and inherits nothing. An id that names nothing
/// is one the server's text has moved on from, by another client's edit or by
/// this same update made before, so its row takes the entry that shows the same
/// value, if there is exactly one that no id claims and an update can change.
/// Of several rows with one id, the one that still shows the entry has it.
#[must_use]
pub fn pair<T: ContactEntry>(stored: &[T], new: &[T]) -> Vec<Option<usize>> {
    let mut pairs = vec![None; new.len()];
    let mut claimed = vec![false; stored.len()];
    for (index, entry) in stored.iter().enumerate() {
        let named = (0..new.len())
            .filter(|row| pairs[*row].is_none() && same_id(entry.id(), new[*row].id()))
            .min_by_key(|row| {
                let likeness = entry.likeness(&new[*row]);
                (likeness.is_none(), likeness)
            });
        if let Some(row) = named {
            pairs[row] = Some(index);
            claimed[index] = true;
        }
    }
    for row in 0..new.len() {
        let unknown = new[row]
            .id()
            .is_some_and(|id| !stored.iter().any(|entry| same_id(entry.id(), Some(id))));
        if !unknown {
            continue;
        }
        let mut alike = (0..stored.len()).filter(|index| {
            !claimed[*index]
                && !stored[*index]
                    .id()
                    .is_some_and(ContactEntryId::is_read_only)
                && stored[*index].likeness(&new[row]).is_some()
        });
        if let (Some(index), None) = (alike.next(), alike.next()) {
            pairs[row] = Some(index);
            claimed[index] = true;
        }
    }
    pairs
}

/// The preference ranks, 1 to 100 and lowest first, after the user chose the
/// `primary` rows. The others keep their order behind them.
///
/// `lead` is the rank of a primary entry no update can change, which the
/// chosen rows then share. With neither there are no ranks, since any rank
/// would read as a primary.
#[must_use]
pub fn rerank(ranks: &[Option<u8>], primary: &[bool], lead: Option<u8>) -> Vec<Option<u8>> {
    if lead.is_none() && !primary.contains(&true) {
        return vec![None; ranks.len()];
    }
    let lead = lead.unwrap_or(1);
    let mut new = primary
        .iter()
        .map(|primary| primary.then_some(lead))
        .collect::<Vec<_>>();
    if lead >= 100 {
        return new;
    }
    let mut others = (0..ranks.len())
        .filter(|index| !primary[*index])
        .filter_map(|index| ranks[index].map(|rank| (rank, index)))
        .collect::<Vec<_>>();
    others.sort_unstable();
    let mut before = None;
    for (rank, index) in others {
        let next = match before {
            Some((old, new)) if old == rank => new,
            Some((_, new)) => rank.max(new + 1).min(100),
            None => rank.max(lead + 1),
        };
        new[index] = Some(next);
        before = Some((rank, next));
    }
    new
}

fn parts(address: &ContactAddress) -> (&[String], [Option<&str>; 4]) {
    (
        &address.street,
        [
            address.locality.as_deref(),
            address.region.as_deref(),
            address.postal_code.as_deref(),
            address.country.as_deref(),
        ],
    )
}

fn has_parts(address: &ContactAddress) -> bool {
    let (street, rest) = parts(address);
    !street.is_empty() || rest.iter().any(Option::is_some)
}

/// `id` for an address read as `address`, noting what [`settled`] asks later.
#[must_use]
pub fn address_id(id: ContactEntryId, address: &ContactAddress) -> ContactEntryId {
    id.observing(&spelling(address))
        .observing(&[address.formatted.as_deref().unwrap_or_default()])
}

fn spelling(address: &ContactAddress) -> Vec<&str> {
    let (street, rest) = parts(address);
    let rest = rest
        .into_iter()
        .flat_map(|part| [if part.is_some() { "+" } else { "-" }, part.unwrap_or("")]);
    street.iter().map(String::as_str).chain(rest).collect()
}

/// The address with one spelling for a part that holds nothing, so that a
/// form's empty box is no change of an absent part. For a read and a create;
/// an update takes [`settled`].
#[must_use]
pub fn without_empty_parts(mut address: ContactAddress) -> ContactAddress {
    for part in [
        &mut address.formatted,
        &mut address.locality,
        &mut address.region,
        &mut address.postal_code,
        &mut address.country,
    ] {
        part.take_if(|part| part.is_empty());
    }
    address.street.retain(|line| !line.is_empty());
    address
}

/// Whether the address has no text at all. A stored one that shows nothing is
/// better hidden, and a submitted one is a row the user emptied.
#[must_use]
pub fn is_blank(address: &ContactAddress) -> bool {
    let (street, rest) = parts(address);
    street
        .iter()
        .map(String::as_str)
        .chain(rest.into_iter().flatten())
        .chain(address.formatted.as_deref())
        .all(str::is_empty)
}

/// The address the user meant with an updated row, without empty parts. A form
/// sends the formatted text back beside the parts, so text the read showed is a
/// rendering of the old parts once those are changed, and a user who corrected
/// the city expects no second one. One who emptied every part expects the
/// address gone, not its old text. The answer depends on the row alone, so an
/// update made twice stores the same.
#[must_use]
pub fn settled(address: &ContactAddress) -> ContactAddress {
    let mut address = without_empty_parts(address.clone());
    if let (Some(id), Some(formatted)) = (&address.id, &address.formatted)
        && id.observed(0, &spelling(&address)) == Some(false)
        && id.observed(1, &[formatted]) == Some(true)
    {
        address.formatted = None;
    }
    address
}

/// Which parts of an address an edit changed, to tell what a server holds
/// beside them that no longer fits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AddressChange {
    pub street: bool,
    pub locality: bool,
    pub region: bool,
    pub postal_code: bool,
    pub country: bool,
    /// Any of the parts, or the formatted text.
    pub place: bool,
}

impl AddressChange {
    #[must_use]
    pub fn between(old: &ContactAddress, new: &ContactAddress) -> Self {
        // Text alone does not say which part of it changed.
        let text = old.formatted != new.formatted;
        let unknown = text && !has_parts(old) && !has_parts(new);
        let mut change = Self {
            street: unknown || old.street != new.street,
            locality: unknown || old.locality != new.locality,
            region: unknown || old.region != new.region,
            postal_code: unknown || old.postal_code != new.postal_code,
            country: unknown || old.country != new.country,
            place: false,
        };
        change.place = text || change.parts();
        change
    }

    /// Whether any part changed.
    #[must_use]
    pub fn parts(&self) -> bool {
        self.street || self.locality || self.region || self.postal_code || self.country
    }
}

/// For each new street line, the stored line it is or corrects, so that a
/// house number stays one. Best effort: the shared street is plain lines. Kept
/// lines match in order, then in any order, and one line in the place of one
/// other is a correction of it.
#[must_use]
pub fn pair_lines(old: &[String], new: &[String]) -> Vec<Option<usize>> {
    let mut pairs = vec![None; new.len()];
    // No street is this long, and the table would be. Equal lines still match.
    let (ordered_old, ordered_new) = if old.len().saturating_mul(new.len()) <= 1 << 16 {
        (old, new)
    } else {
        (&old[..0], &new[..0])
    };
    let all = (old, new);
    let (old, new) = (ordered_old, ordered_new);
    // Longest common subsequence of the tails.
    let width = new.len() + 1;
    let mut common = vec![0_usize; (old.len() + 1) * width];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            common[i * width + j] = if old[i] == new[j] {
                common[(i + 1) * width + j + 1] + 1
            } else {
                common[(i + 1) * width + j].max(common[i * width + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < old.len() && j < new.len() {
        if old[i] == new[j] {
            pairs[j] = Some(i);
            i += 1;
            j += 1;
        } else if common[(i + 1) * width + j] >= common[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    let (old, new) = all;
    let mut left = (0..old.len())
        .filter(|index| !pairs.contains(&Some(*index)))
        .collect::<Vec<_>>();
    let in_order = left.len() == 1 && pairs.iter().filter(|pair| pair.is_none()).count() == 1;
    for (pair, line) in pairs.iter_mut().zip(new) {
        if pair.is_none()
            && let Some(at) = left.iter().position(|index| old[*index] == *line)
        {
            *pair = Some(left.remove(at));
        }
    }
    if let ([index], true, Some(at)) = (
        left.as_slice(),
        in_order,
        pairs.iter().position(Option::is_none),
    ) && *index == at
    {
        pairs[at] = Some(*index);
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_entry_ids_use_the_same_bytes_on_every_target() {
        let id = ContactEntryId::new(&["owner", "entry"]).observing(&["city"]);
        assert_eq!(id.as_str(), "wdb0012a8e464528a-58142f55cfe7e8d6");
    }

    #[test]
    fn an_absent_observation_never_wraps_to_the_entry_token() {
        let id = ContactEntryId::new(&["owner"]);
        assert_eq!(id.observed(usize::MAX, &["owner"]), None);
    }

    fn email(id: Option<&str>, value: &str, kind: &str, is_primary: bool) -> ContactEmail {
        ContactEmail {
            id: id.map(|id| ContactEntryId::new(&[id])),
            value: value.to_string(),
            kind: Some(kind.to_string()),
            is_primary,
        }
    }

    #[test]
    fn a_row_edits_the_entry_its_id_names_and_no_other() {
        let a = email(Some("a"), "a@x", "work", false);
        let b = email(Some("b"), "b@x", "work", false);
        let stored = [a.clone(), b.clone()];
        let row = |id: Option<&str>, value: &str| email(id, value, "work", false);
        for (new, expected) in [
            // Edited, reordered, and values exchanged.
            (
                vec![row(Some("b"), "c@x"), row(Some("a"), "d@x")],
                vec![Some(1), Some(0)],
            ),
            (
                vec![row(Some("b"), "a@x"), row(Some("a"), "b@x")],
                vec![Some(1), Some(0)],
            ),
            // Deleted and typed again.
            (vec![row(None, "a@x"), b.clone()], vec![None, Some(1)]),
            // A copied row: the untouched one keeps the entry.
            (vec![row(Some("a"), "c@x"), a.clone()], vec![None, Some(0)]),
            // A copied row that shows another entry is still a copy.
            (vec![a.clone(), row(Some("a"), "b@x")], vec![Some(0), None]),
            // The entry's text changed since the read.
            (vec![row(Some("old"), "a@x")], vec![Some(0)]),
            (vec![row(Some("old"), "c@x")], vec![None]),
            // An id claims the entry before a likeness does.
            (
                vec![row(Some("old"), "a@x"), row(Some("a"), "c@x")],
                vec![None, Some(0)],
            ),
        ] {
            assert_eq!(pair(&stored, &new), expected, "{new:?}");
        }
        // Which of two equal entries an old id meant is unknown, and a
        // read-only one is reached by its id alone.
        let twins = [row(Some("a"), "a@x"), row(Some("b"), "a@x")];
        assert_eq!(pair(&twins, &[row(Some("old"), "a@x")]), [None]);
        let labelled = [twins[0].clone(), email(Some("b"), "a@x", "home", false)];
        assert_eq!(pair(&labelled, &[row(Some("old"), "a@x")]), [None]);
        let mut profile = a;
        profile.id = profile.id.map(ContactEntryId::read_only);
        assert_eq!(pair(&[profile.clone()], &[row(Some("old"), "a@x")]), [None]);
        assert_eq!(pair(&[profile], &[row(Some("a"), "a@x")]), [Some(0)]);
    }

    #[test]
    fn a_list_is_unchanged_with_its_ids_or_without_any() {
        let a = email(Some("a"), "a@x", "work", false);
        let b = email(Some("b"), "b@x", "work", false);
        let stored = [a.clone(), b.clone()];
        let bare = |row: &ContactEmail| ContactEmail {
            id: None,
            ..row.clone()
        };
        let swapped = [
            email(Some("b"), "a@x", "work", false),
            email(Some("a"), "b@x", "work", false),
        ];
        assert!(unchanged(&stored, &stored, true));
        assert!(unchanged(&stored, &[bare(&a), bare(&b)], true));
        assert!(!unchanged(&stored, &[bare(&a), b.clone()], true));
        assert!(!unchanged(&stored, &swapped, false));
        for reordered in [[b.clone(), a.clone()], [bare(&b), bare(&a)]] {
            assert!(unchanged(&stored, &reordered, false));
            assert!(!unchanged(&stored, &reordered, true));
        }
        assert!(!unchanged(&[a.clone(), a.clone()], &[a, b], false));
    }

    #[test]
    fn a_list_shown_already_is_unchanged_under_outdated_ids() {
        let row = |id: &str, value: &str| email(Some(id), value, "work", false);
        // Two rows edited to one value, and the same update made again.
        let twins = [row("a", "x"), row("b", "x")];
        for ordered in [true, false] {
            assert!(unchanged(
                &twins,
                &[row("old", "x"), row("older", "x")],
                ordered
            ));
            assert!(!unchanged(
                &twins,
                &[row("old", "x"), row("older", "y")],
                ordered
            ));
            assert!(!unchanged(&twins, &[row("old", "x")], ordered));
            // A copy of a row that is still there is a new entry.
            assert!(!unchanged(&twins, &[row("a", "x"), row("a", "x")], ordered));
        }
        assert!(unchanged(&twins, &[row("old", "x"), row("a", "x")], false));

        let stored = address(&["Main"], Some("Oslo"), Some("Main, Oslo"));
        let mut sent = address(&["Main"], Some("Oslo"), None);
        assert!(!unchanged(
            std::slice::from_ref(&stored),
            std::slice::from_ref(&sent),
            false
        ));
        sent.id = Some(ContactEntryId::new(&["old"]));
        assert!(unchanged(
            std::slice::from_ref(&stored),
            std::slice::from_ref(&sent),
            false
        ));
        sent.formatted = Some("Reception".into());
        assert!(!unchanged(&[stored], &[sent], false));
    }

    #[test]
    fn a_repeated_address_edit_reserves_explicit_formatting_first() {
        let row = |id: &str, formatted| {
            let mut row = address(&["Main"], Some("Oslo"), formatted);
            row.id = Some(ContactEntryId::new(&[id]));
            row
        };
        let stored = [row("a", Some("Reception")), row("b", Some("Main, Oslo"))];
        // The server filled in the second address. Only the first one can
        // satisfy the explicit text, even when the server reversed the list.
        let mut sent = [row("old", None), row("older", Some("Reception"))];
        assert!(unchanged(&stored, &sent, false));
        assert!(!unchanged(&stored, &sent, true));
        sent.reverse();
        assert!(unchanged(&stored, &sent, false));
        assert!(unchanged(&stored, &sent, true));
        sent[1].formatted = Some("Reception".into());
        assert!(!unchanged(&stored, &sent, false));
    }

    #[test]
    fn an_empty_unit_is_no_second_department() {
        let mut violations = Vec::new();
        let row = |units: &[&str]| ContactOrganization {
            units: units.iter().map(ToString::to_string).collect(),
            ..ContactOrganization::default()
        };
        check_departments(&[row(&["", "Lab"]), row(&["Lab", ""])], &mut violations);
        assert!(violations.is_empty());
        check_departments(&[row(&["Lab"]), row(&["A", "", "B"])], &mut violations);
        assert_eq!(violations[0].indices, [1]);
    }

    #[test]
    fn ids_ignore_order_and_tell_equal_text_apart() {
        let mut first = EntryIds::new("card");
        let mut second = EntryIds::new("card");
        let [a, b, twin] = ["a", "b", "a"].map(|text| first.mint(text));
        assert_eq!([&b, &a], [&second.mint("b"), &second.mint("a")]);
        assert!(!a.same_entry(&twin));
        assert!(!a.same_entry(&EntryIds::new("other").mint("a")));
        assert!(a.same_entry(&a.clone().read_only().observing(&["x"])));
        assert!(!ContactEntryId::new(&["a", "bc"]).same_entry(&ContactEntryId::new(&["ab", "c"])));
        assert!(
            ContactEntryId::from(String::new())
                .read_only()
                .is_read_only()
        );
        // Consumers store ids: the text of one cannot change.
        assert_eq!(ContactEntryId::new(&[]).as_str(), "wcbf29ce484222325");
    }

    #[test]
    fn a_new_primary_leads_and_the_others_keep_their_order() {
        let ranks = [Some(1), Some(2), None, Some(9), Some(2)];
        for (primary, expected) in [
            (2, [Some(2), Some(3), Some(1), Some(9), Some(3)]),
            (3, [Some(2), Some(3), None, Some(1), Some(3)]),
        ] {
            let mut flags = [false; 5];
            flags[primary] = true;
            assert_eq!(rerank(&ranks, &flags, None), expected);
        }
        assert_eq!(rerank(&ranks, &[false; 5], None), [None; 5]);
        // Behind an entry that keeps its rank.
        assert_eq!(
            rerank(&ranks, &[false, true, false, false, false], Some(3)),
            [Some(4), Some(3), None, Some(9), Some(5)]
        );
        assert_eq!(rerank(&ranks, &[false; 5], Some(100)), [None; 5]);
        let full = (1..=100).map(Some).chain([None]).collect::<Vec<_>>();
        let mut flags = vec![false; 101];
        flags[100] = true;
        let new = rerank(&full, &flags, None);
        assert_eq!((new[0], new[98], new[99]), (Some(2), Some(100), Some(100)));
    }

    fn address(street: &[&str], locality: Option<&str>, formatted: Option<&str>) -> ContactAddress {
        ContactAddress {
            id: None,
            kind: None,
            formatted: formatted.map(str::to_string),
            street: street.iter().map(ToString::to_string).collect(),
            locality: locality.map(str::to_string),
            region: None,
            postal_code: None,
            country: None,
            is_primary: false,
        }
    }

    #[test]
    fn a_formatted_text_of_the_old_parts_goes_with_them() {
        let mut stored = address(&["1 High St"], Some("Oslo"), Some("1 High St, Oslo"));
        stored.id = Some(address_id(ContactEntryId::new(&["a"]), &stored));
        assert_eq!(settled(&stored), stored);
        let mut moved = stored.clone();
        moved.locality = Some("Bergen".to_string());
        assert_eq!(settled(&moved).formatted, None);
        moved.formatted = Some("1 High St, Bergen".to_string());
        assert_eq!(settled(&moved), moved);
        let bare = ContactAddress { id: None, ..moved };
        assert_eq!(settled(&bare), bare);
        // Emptied, whichever way the form spells it.
        for (street, locality) in [(vec![], None), (vec![String::new()], Some(String::new()))] {
            let emptied = ContactAddress {
                street,
                locality,
                ..stored.clone()
            };
            assert!(is_blank(&settled(&emptied)));
        }
        // Text that never had parts is no rendering of any.
        let mut text = address(&[], None, Some("Reception"));
        text.id = Some(address_id(ContactEntryId::new(&["a"]), &text));
        text.locality = Some(String::new());
        assert_eq!(settled(&text).formatted.as_deref(), Some("Reception"));
    }

    #[test]
    fn text_without_parts_can_change_every_part() {
        let old = address(&[], None, Some("Oslo, Norway"));
        let new = address(&[], None, Some("Malmo, Sweden"));
        assert!(AddressChange::between(&old, &new).country);
        let old = address(&["1 High St"], None, None);
        let new = address(&["1 High St"], None, Some("1 High St"));
        let change = AddressChange::between(&old, &new);
        assert!(change.place && !change.parts());
    }

    #[test]
    fn street_lines_keep_what_they_were() {
        for (old, new, expected) in [
            (
                &["12", "Main", "4"][..],
                &["12", "Maine", "4"][..],
                vec![Some(0), Some(1), Some(2)],
            ),
            (
                &["12", "Main", "4"],
                &["Main", "12", "4"],
                vec![Some(1), Some(0), Some(2)],
            ),
            (
                &["12", "Main", "12"],
                &["Main", "12"],
                vec![Some(1), Some(2)],
            ),
            (
                &["Box 1", "Main"],
                &["Apt 2", "Box 1", "Main"],
                vec![None, Some(0), Some(1)],
            ),
            // Not in the place of the one that went.
            (&["12", "Main"], &["Main", "Oslo"], vec![Some(1), None]),
            (&["12", "Main"], &["90 River Road"], vec![None]),
            (&[], &["Main"], vec![None]),
        ] {
            let lines = |lines: &[&str]| lines.iter().map(ToString::to_string).collect::<Vec<_>>();
            assert_eq!(pair_lines(&lines(old), &lines(new)), expected, "{new:?}");
        }
    }
}
