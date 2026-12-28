//! What a new display name does to the structured name a contact already has.
//!
//! The shared contact model holds one display name, while vCard, JSContact and
//! Google People hold parts. A user who corrects a name expects every client to
//! show the correction and the parts they did not touch to stay, so a change
//! inside one part changes that part alone. Any other new name is written
//! whole: guessing parts would invent a surname for a company, a department or
//! a name in another order. The rule is one for every provider; each provider
//! keeps its own wire form, and what it does with a whole name.

/// What a part of a structured name is, in the order a name is usually shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum NamePartKind {
    /// "Dr.", "Mrs."
    Prefix,
    Given,
    Middle,
    Family,
    /// A second surname held apart from the first, as in Spanish names.
    SecondFamily,
    /// "Jr.", "III", where it is held apart from other suffixes.
    Generation,
    /// "PhD", or any suffix where the provider has one slot.
    Suffix,
}

impl NamePartKind {
    /// Clients leave these out of a display name. A name without its given or
    /// family part is a different name.
    fn is_optional(self) -> bool {
        matches!(
            self,
            Self::Prefix | Self::Middle | Self::Generation | Self::Suffix
        )
    }

    fn is_family(self) -> bool {
        matches!(self, Self::Family | Self::SecondFamily)
    }
}

/// One part of a structured name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NamePart<'a> {
    pub kind: NamePartKind,
    pub text: &'a str,
}

/// How a stored name spells itself, for a provider that states the order and
/// the separators of its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NameSegment<'a> {
    /// Index into the parts.
    Part(usize),
    /// Formatting, which can go with a part beside it.
    Separator(&'a str),
    /// Text of the name that is no known part. No edit touches it.
    Opaque(&'a str),
}

impl<'a> NameSegment<'a> {
    fn text(self, parts: &[NamePart<'a>]) -> &'a str {
        match self {
            Self::Part(index) => parts[index].text,
            Self::Separator(text) | Self::Opaque(text) => text,
        }
    }
}

/// What to do with the stored parts.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NameEdit {
    /// The new name is the one shown: no rename.
    Unchanged,
    /// Another spelling of the parts as they are.
    Keep,
    /// The part at `index` becomes `text`, and is removed when that is empty.
    Part { index: usize, text: String },
    /// The parts say nothing about the new name: write it undivided.
    Whole,
}

/// The parts as one name: "Dr. Ada Byron Lovelace Jr.".
#[must_use]
pub fn compose(parts: &[NamePart<'_>]) -> String {
    join(&natural_order(parts), parts)
}

/// The name a provider's own order and separators spell.
///
/// # Panics
///
/// When a [`NameSegment::Part`] is not an index into `parts`.
#[must_use]
pub fn compose_listed(parts: &[NamePart<'_>], listed: &[NameSegment<'_>]) -> String {
    listed.iter().map(|segment| segment.text(parts)).collect()
}

/// Decide what the new name `new` does to `parts`. `shown` is the display name
/// the user saw, and `listed` the provider's own spelling where it states one.
/// `new` is not blank: a blank name clears the parts.
///
/// # Panics
///
/// When a [`NameSegment::Part`] in `listed` is not an index into `parts`.
#[must_use]
pub fn edit(
    parts: &[NamePart<'_>],
    listed: Option<&[NameSegment<'_>]>,
    shown: Option<&str>,
    new: &str,
) -> NameEdit {
    if shown == Some(new) {
        return NameEdit::Unchanged;
    }
    if parts.iter().all(|part| part.text.trim().is_empty()) {
        return NameEdit::Whole;
    }
    if spells(parts, new) || listed.is_some_and(|listed| compose_listed(parts, listed) == new) {
        return NameEdit::Keep;
    }
    let Some(shown) = shown else {
        return NameEdit::Whole;
    };
    let old_words = shown.split_whitespace().collect::<Vec<_>>();
    let new_words = new.split_whitespace().collect::<Vec<_>>();
    // Spacing divides no parts, so a change of it alone changes none.
    if old_words == new_words {
        return NameEdit::Keep;
    }
    let mut found = listed.map_or_else(Vec::new, |listed| listed_edits(parts, listed, shown, new));
    if found.is_empty() {
        let Some(old_parts) = only(shown_parts(parts, listed, &old_words)) else {
            return NameEdit::Whole;
        };
        // The new name can be made of stored parts alone.
        match shown_parts(parts, listed, &new_words).as_slice() {
            [] => {}
            [new_parts] if new_parts.iter().all(|index| old_parts.contains(index)) => {}
            // The user typed a part the display name left out, such as a
            // middle name.
            [new_parts] if is_subsequence(&old_parts, new_parts) => return NameEdit::Keep,
            // Written over the part in its place, a hidden part would stand
            // twice, and with several ways to read the name one may be hidden.
            _ => return NameEdit::Whole,
        }
        found.extend(word_edit(parts, &old_parts, &old_words, &new_words));
    }
    // More than one part could have changed: neither is certain.
    let Some((index, text)) = found.pop().filter(|_| found.is_empty()) else {
        return NameEdit::Whole;
    };
    // Without its given or family name the hidden parts would become the name.
    let kind = parts[index].kind;
    let remains = |other: NamePartKind| other == kind || (other.is_family() && kind.is_family());
    if text.is_empty()
        && !kind.is_optional()
        && !parts.iter().enumerate().any(|(other, part)| {
            other != index && remains(part.kind) && !part.text.trim().is_empty()
        })
    {
        return NameEdit::Whole;
    }
    NameEdit::Part { index, text }
}

fn natural_order(parts: &[NamePart<'_>]) -> Vec<usize> {
    let mut order = (0..parts.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| parts[*index].kind);
    order
}

fn join(order: &[usize], parts: &[NamePart<'_>]) -> String {
    order
        .iter()
        .map(|index| parts[*index].text)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the parts already spell `name`, as "Ada Lovelace" or as the
/// "Lovelace, Ada" an address book files by.
fn spells(parts: &[NamePart<'_>], name: &str) -> bool {
    let order = natural_order(parts);
    if join(&order, parts) == name {
        return true;
    }
    let has_given = parts
        .iter()
        .any(|part| part.kind == NamePartKind::Given && !part.text.is_empty());
    let (family, rest): (Vec<_>, Vec<_>) = order
        .into_iter()
        .partition(|index| parts[*index].kind.is_family());
    let family = join(&family, parts);
    has_given && !family.is_empty() && format!("{family}, {}", join(&rest, parts)) == name
}

/// Every one-part change that turns the provider's own spelling into `new`.
/// The separators are known, so "Jean-Pierre" and a name written without
/// spaces divide where the server says they do. Empty when the shown name is
/// not that spelling.
fn listed_edits(
    parts: &[NamePart<'_>],
    listed: &[NameSegment<'_>],
    shown: &str,
    new: &str,
) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    if compose_listed(parts, listed) != shown {
        return found;
    }
    let separator = |at: Option<usize>| match at.and_then(|at| listed.get(at)) {
        Some(NameSegment::Separator(text)) => Some(text.len()),
        _ => None,
    };
    let mut start = 0;
    for (at, segment) in listed.iter().enumerate() {
        let text = segment.text(parts);
        let end = start + text.len();
        if let NameSegment::Part(index) = segment
            && !text.is_empty()
        {
            let changed = new
                .strip_prefix(&shown[..start])
                .and_then(|rest| rest.strip_suffix(&shown[end..]));
            if let Some(changed) = changed
                && changed.trim() == changed
                && !changed.is_empty()
                && changed.split_whitespace().count() == text.split_whitespace().count()
                && !changed.contains(',')
                && !text.contains(',')
            {
                found.push((*index, changed.to_string()));
            }
            let before = separator(at.checked_sub(1));
            let after = separator(at.checked_add(1));
            let without =
                |start: usize, end: usize| new.strip_prefix(&shown[..start]) == Some(&shown[end..]);
            let removed = match (before, after) {
                (None, None) => without(start, end),
                (before, after) => {
                    before.is_some_and(|len| without(start - len, end))
                        || after.is_some_and(|len| without(start, end + len))
                }
            };
            if removed {
                found.push((*index, String::new()));
            }
        }
        start = end;
    }
    found
}

/// The one-part change between two names compared word by word. Parts the old
/// display name did not show stay: replacing one word of a name is usually a
/// correction, and the user was never shown what else would go.
fn word_edit(
    parts: &[NamePart<'_>],
    old_parts: &[usize],
    old: &[&str],
    new: &[&str],
) -> Option<(usize, String)> {
    let owners = old_parts
        .iter()
        .flat_map(|index| words(parts[*index].text).map(move |_| *index))
        .collect::<Vec<_>>();
    let same = |(a, b): &(&&str, &&str)| a == b;
    let head = old.iter().zip(new).take_while(same).count();
    let tail = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(same)
        .count();
    // With a repeated word the change could sit in more than one place.
    if head + tail > old.len().min(new.len()) {
        return None;
    }
    let changed = head..old.len() - tail;
    let replacement = &new[head..new.len() - tail];
    let part = *owners.get(changed.start)?;
    if changed.is_empty()
        || owners[changed.clone()].iter().any(|owner| *owner != part)
        || parts[part].text.contains(',')
    {
        return None;
    }
    if replacement.is_empty() {
        if old[changed.clone()].iter().any(|word| word.contains(',')) {
            return None;
        }
    } else if replacement.len() != changed.len()
        || !old[changed.clone()]
            .iter()
            .zip(replacement)
            .all(|(old, new)| {
                let bare = bare_word(new);
                edge_commas(old) == edge_commas(new) && !bare.is_empty() && !bare.contains(',')
            })
    {
        return None;
    }
    let mut kept = Vec::new();
    for (at, owner) in owners.iter().enumerate() {
        if *owner != part {
            continue;
        }
        if changed.contains(&at) {
            kept.extend(replacement.get(at - head).map(|word| bare_word(word)));
        } else {
            kept.push(bare_word(old[at]));
        }
    }
    Some((part, kept.join(" ")))
}

/// The parts a display name shows, in its order, for each way it fits them. It
/// has to show the whole given and family name.
fn shown_parts(
    parts: &[NamePart<'_>],
    listed: Option<&[NameSegment<'_>]>,
    display: &[&str],
) -> Vec<Vec<usize>> {
    let display = display
        .iter()
        .map(|word| bare_word(word))
        .collect::<Vec<_>>();
    let natural = natural_order(parts);
    let (mut family_first, rest): (Vec<_>, Vec<_>) = natural
        .iter()
        .copied()
        .partition(|index| parts[*index].kind.is_family());
    family_first.extend(rest);
    let listed = listed.map(|listed| {
        listed
            .iter()
            .filter_map(|segment| match segment {
                NameSegment::Part(index) => Some(*index),
                _ => None,
            })
            .collect()
    });
    let mut found: Vec<Vec<usize>> = Vec::new();
    for order in [Some(natural), Some(family_first), listed]
        .into_iter()
        .flatten()
    {
        for fit in fits(parts, &order, &display) {
            if !found.contains(&fit) {
                found.push(fit);
            }
        }
    }
    found
}

/// The one way there is, if there is one.
fn only(mut fits: Vec<Vec<usize>>) -> Option<Vec<usize>> {
    fits.pop().filter(|_| fits.is_empty())
}

/// The ways `display` shows the parts in `order`, at most two: one proves the
/// fit, a second that it is ambiguous.
fn fits(parts: &[NamePart<'_>], order: &[usize], display: &[&str]) -> Vec<Vec<usize>> {
    // Ways to spell the first `n` words, by `n`.
    let mut reached = std::collections::BTreeMap::from([(0, vec![Vec::new()])]);
    for index in order {
        let part = parts[*index];
        let text = words(part.text).collect::<Vec<_>>();
        if text.is_empty() {
            continue;
        }
        let mut next = if part.kind.is_optional() {
            reached.clone()
        } else {
            std::collections::BTreeMap::new()
        };
        for (at, ways) in reached {
            if !display[at..].starts_with(&text) {
                continue;
            }
            let into: &mut Vec<Vec<usize>> = next.entry(at + text.len()).or_default();
            for mut way in ways {
                if into.len() < 2 {
                    way.push(*index);
                    into.push(way);
                }
            }
        }
        reached = next;
    }
    reached.remove(&display.len()).unwrap_or_default()
}

fn is_subsequence(short: &[usize], long: &[usize]) -> bool {
    let mut long = long.iter();
    short.iter().all(|index| long.any(|other| other == index))
}

/// A part can list several names, divided by commas.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| ch.is_whitespace() || ch == ',')
        .filter(|word| !word.is_empty())
}

fn bare_word(word: &str) -> &str {
    word.trim_matches(',')
}

fn edge_commas(word: &str) -> (usize, usize) {
    (
        word.len() - word.trim_start_matches(',').len(),
        word.len() - word.trim_end_matches(',').len(),
    )
}

#[cfg(test)]
mod tests {
    use super::NamePartKind::{Family, Generation, Given, Middle, Prefix, SecondFamily};
    use super::NameSegment::{Opaque, Part as At, Separator};
    use super::*;

    fn name<'a>(parts: &[(NamePartKind, &'a str)]) -> Vec<NamePart<'a>> {
        parts
            .iter()
            .map(|(kind, text)| NamePart { kind: *kind, text })
            .collect()
    }

    fn part(index: usize, text: &str) -> NameEdit {
        NameEdit::Part {
            index,
            text: text.to_string(),
        }
    }

    #[test]
    fn an_edit_without_a_stated_order_goes_by_words() {
        let doe = &[(Given, "Jane"), (Middle, "Q"), (Family, "Doe")][..];
        let hidden = &[
            (Given, "Jane"),
            (Middle, "Q"),
            (Family, "Doe"),
            (Generation, "Jr."),
        ][..];
        let two = &[
            (Given, "Jane"),
            (Middle, "Anne"),
            (Middle, "Marie"),
            (Family, "Doe"),
        ][..];
        let beth = &[
            (Given, "Jane"),
            (Middle, "Ann"),
            (Middle, "Beth"),
            (Middle, "Beth"),
            (Middle, "Ann Beth"),
            (Family, "Doe"),
        ][..];
        let spanish = &[(Given, "Ana"), (Family, "Garcia"), (SecondFamily, "Lopez")][..];
        for (parts, shown, new, expected) in [
            (doe, "Jane Q Doe", "Jane Q Doe", NameEdit::Unchanged),
            (doe, "Jane Q Doe", "Jane Q Roe", part(2, "Roe")),
            (doe, "Jane Q Doe", "Jane Doe", part(1, "")),
            (doe, "Jane Doe", "Jane Roe", part(2, "Roe")),
            (doe, "Doe, Jane Q", "Roe, Jane Q", part(2, "Roe")),
            (doe, "Jane Doe", "Doe, Jane Q", NameEdit::Keep),
            (doe, "Jane Q Doe", "Jane  Q Doe", NameEdit::Keep),
            (doe, "Jane Q Doe", "Q Doe", NameEdit::Whole),
            (doe, "Jane Q Doe", "John Q Roe", NameEdit::Whole),
            (doe, "Jane Q Doe", "Jane Q Doe,Jr.", NameEdit::Whole),
            (doe, "Acme", "Acme Ltd", NameEdit::Whole),
            // The user typed the hidden middle name; the suffix stays hidden.
            (hidden, "Jane Doe", "Jane Q Doe", NameEdit::Keep),
            (hidden, "Jane Q Doe", "Jane Doe", part(1, "")),
            // Either of two parts of one kind can be the hidden one.
            (two, "Jane Anne Doe", "Jane Anna Doe", part(1, "Anna")),
            (two, "Jane Marie Doe", "Jane Maria Doe", part(2, "Maria")),
            // Marie stands in the name already, once.
            (two, "Jane Anne Doe", "Jane Marie Doe", NameEdit::Whole),
            (two, "Jane Anne Doe", "Jane Anne Marie Doe", NameEdit::Keep),
            (
                beth,
                "Jane Ann Beth, Beth Doe",
                "Jane Ann Beth, Doe",
                NameEdit::Whole,
            ),
            // A second surname can go, the only one cannot.
            (spanish, "Ana Garcia Lopez", "Ana Garcia", part(2, "")),
            (spanish, "Ana Garcia Lopez", "Garcia Lopez", NameEdit::Whole),
        ] {
            assert_eq!(
                edit(&name(parts), None, Some(shown), new),
                expected,
                "{shown} -> {new}"
            );
        }
    }

    /// The server says where the parts divide, so words need not.
    #[test]
    fn an_edit_of_a_stated_spelling_goes_by_its_separators() {
        let min_jun = &[(Family, "Kim"), (Given, "Min-jun")][..];
        let jean = &[(Given, "Jean"), (Given, "Pierre"), (Family, "Dupont")][..];
        let jean_order = &[At(0), Separator("-"), At(1), Separator(" "), At(2)][..];
        let anna = &[(Given, "Anna"), (Middle, "a")][..];
        let kim = &[(Family, "Kim"), (Given, "Kim")][..];
        let titled = &[(Family, "Doe"), (Prefix, "Dr."), (Given, "Jane")][..];
        let titled_order = &[At(0), Separator(", "), At(1), Separator(" "), At(2)][..];
        let opaque = &[(Given, "Jane"), (Family, "Doe")][..];
        let opaque_order = &[
            At(0),
            Separator(" "),
            Opaque("bint"),
            Separator(" "),
            At(1),
            Opaque("!"),
        ][..];
        for (parts, order, shown, new, expected) in [
            (
                min_jun,
                &[At(0), At(1)][..],
                "KimMin-jun",
                "KimMin-ho",
                part(1, "Min-ho"),
            ),
            (
                jean,
                jean_order,
                "Jean-Pierre Dupont",
                "Jean-Paul Dupont",
                part(1, "Paul"),
            ),
            // "Jean-Paul" and "Pierre", or "Jean" and "Paul-Pierre".
            (
                jean,
                jean_order,
                "Jean-Pierre Dupont",
                "Jean-Paul-Pierre Dupont",
                NameEdit::Whole,
            ),
            (
                kim,
                &[At(0), Separator(" "), At(1)][..],
                "Kim Kim",
                "Kim Lee",
                part(1, "Lee"),
            ),
            // "Ann" and "a", or "Anna" without the "a".
            (anna, &[At(0), At(1)][..], "Annaa", "Anna", NameEdit::Whole),
            (
                titled,
                titled_order,
                "Doe, Dr. Jane",
                "Doe, Jane",
                part(1, ""),
            ),
            (
                opaque,
                opaque_order,
                "Jane bint Doe!",
                "Jane bint Roe!",
                part(1, "Roe"),
            ),
            (
                opaque,
                opaque_order,
                "Jane bint Doe!",
                "Jane Doe!",
                NameEdit::Whole,
            ),
            (
                jean,
                jean_order,
                "Jean-Pierre Dupont",
                " Jean-Pierre Dupont",
                NameEdit::Keep,
            ),
            // Shown in words of its own: the separators say nothing.
            (
                jean,
                jean_order,
                "Jean Pierre Dupont",
                "Jean Paul Dupont",
                part(1, "Paul"),
            ),
        ] {
            assert_eq!(
                edit(&name(parts), Some(order), Some(shown), new),
                expected,
                "{shown} -> {new}"
            );
        }
    }

    #[test]
    fn a_name_without_parts_or_a_shown_name_is_written_whole() {
        assert_eq!(edit(&[], None, Some("Acme"), "Acme  Ltd"), NameEdit::Whole);
        let ada = name(&[(Given, "Ada"), (Family, "King")]);
        assert_eq!(edit(&ada, None, None, "Ada Lovelace"), NameEdit::Whole);
        assert_eq!(edit(&ada, None, None, "King, Ada"), NameEdit::Keep);
    }
}
