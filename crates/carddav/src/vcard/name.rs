//! What a new display name does to the structured name (N) a card already has.
//!
//! The shared contact model holds one display name, while N holds parts. A user
//! who corrects a name expects every client to show the correction and the
//! parts they did not touch to stay, so a correction inside one part changes
//! that part alone. Any other new name goes whole into the family part, as on
//! a created card: guessing parts would invent a surname for a company, a
//! department or a name in another order.

use super::{
    ContentLine, LineWriter, VCardVersion, VCardWriteError, display_name_from_n, escape_text,
    raw_components, writable_text,
};

const FAMILY: usize = 0;
const GIVEN: usize = 1;
const ADDITIONAL: usize = 2;
const PREFIX: usize = 3;
const SUFFIX: usize = 4;
const COMPONENTS: usize = 5;
// RFC 9554 repeats parts of the family name and the suffix here.
const SECONDARY_SURNAME: usize = 5;
const GENERATION: usize = 6;

const NATURAL: [usize; COMPONENTS] = [PREFIX, GIVEN, ADDITIONAL, FAMILY, SUFFIX];
const FAMILY_FIRST: [usize; COMPONENTS] = [FAMILY, PREFIX, GIVEN, ADDITIONAL, SUFFIX];

#[derive(Debug, Clone, Default)]
pub(super) struct Component {
    text: String,
    /// The untouched wire text, where it can be written again as it is. It
    /// keeps a list of names a list.
    wire: Option<String>,
}

impl Component {
    fn new(text: String) -> Self {
        Self { text, wire: None }
    }
}

/// The components of the one N line that replaces `lines`, or `None` when
/// those lines stay. `current` is the name the card shows, and an empty `new`
/// clears it.
pub(super) fn rewrite(
    lines: &[ContentLine],
    current: Option<&str>,
    new: &str,
    version: VCardVersion,
) -> Option<Vec<Component>> {
    let names = lines
        .iter()
        .filter(|line| !line.value.is_empty())
        .map(|line| components(line, version))
        .collect::<Vec<_>>();
    // SORT-AS spells the old name for sorting, on an empty N too, so a line
    // that has it never stays as it is.
    let sorts_apart = lines
        .iter()
        .any(|line| line.param("SORT-AS").next().is_some());
    let mut populated = names
        .iter()
        .filter(|parts| parts.iter().any(|part| !part.text.is_empty()))
        .peekable();
    if populated.peek().is_none() {
        // Nothing in the card holds the old name. Company cards carry an empty
        // N on purpose, so only a card that had no name at all gets one.
        let unnamed = current.is_none_or(|name| name.trim().is_empty());
        if unnamed && !new.is_empty() {
            return Some(whole(new));
        }
        return sorts_apart.then(|| whole(""));
    }
    if new.is_empty() {
        return Some(whole(""));
    }
    if populated.all(|parts| renders(parts, new)) {
        return names
            .into_iter()
            .rfind(|parts| sorts_apart && renders(parts, new));
    }
    // The last N is the one a read shows.
    let edited = names
        .last()
        .zip(current)
        .and_then(|(parts, current)| edit_one_part(parts, current, new));
    Some(edited.unwrap_or_else(|| whole(new)))
}

/// Write the N line. Every part is either server text made writable or the
/// display name, which FN has already accepted.
pub(super) fn append(lines: &mut LineWriter, parts: &[Component]) -> Result<(), VCardWriteError> {
    let texts = parts
        .iter()
        .map(|part| writable_text(&part.text))
        .collect::<Vec<_>>();
    if lines.version == VCardVersion::V21 {
        let texts = texts.iter().map(String::as_str).collect::<Vec<_>>();
        return lines.text("N", "display name", &texts);
    }
    let wire = parts
        .iter()
        .zip(&texts)
        .map(|(part, text)| part.wire.clone().unwrap_or_else(|| escape_text(text)))
        .collect::<Vec<_>>();
    lines.line(&format!("N:{}", wire.join(";")));
    Ok(())
}

fn whole(name: &str) -> Vec<Component> {
    let mut parts = vec![Component::default(); COMPONENTS];
    parts[FAMILY].text = name.to_string();
    parts
}

fn components(line: &ContentLine, version: VCardVersion) -> Vec<Component> {
    let keeps_wire = version != VCardVersion::V21 && !line.is_quoted_printable();
    let mut parts = raw_components(&line.value)
        .into_iter()
        .map(|raw| {
            // A cut-off escape at the end of a component would escape the
            // separator written after it.
            let backslashes = raw.len() - raw.trim_end_matches('\\').len();
            let embeds = backslashes.is_multiple_of(2) && writable_text(raw) == raw;
            Component {
                text: line.text(raw),
                wire: (keeps_wire && embeds).then(|| raw.to_string()),
            }
        })
        .collect::<Vec<_>>();
    if parts.len() < COMPONENTS {
        parts.resize_with(COMPONENTS, Component::default);
    }
    parts
}

/// Whether the parts already spell `name`, as "Ada Lovelace" or as the
/// "Lovelace, Ada" an address book files by.
fn renders(parts: &[Component], name: &str) -> bool {
    let mut texts = parts
        .iter()
        .map(|part| part.text.clone())
        .collect::<Vec<_>>();
    if display_name_from_n(&texts) == name {
        return true;
    }
    if texts[FAMILY].is_empty() || texts[GIVEN].is_empty() {
        return false;
    }
    let family = std::mem::take(&mut texts[FAMILY]);
    format!("{family}, {}", display_name_from_n(&texts)) == name
}

/// Apply a change that lies inside one component, or `None` when it cannot be
/// assigned to one with certainty. Parts the old display name did not show
/// (a middle name, "Dr.") stay: replacing one word of a name is usually a
/// correction, and the user was never shown what else would go.
fn edit_one_part(parts: &[Component], old: &str, new: &str) -> Option<Vec<Component>> {
    let old = old.split_whitespace().collect::<Vec<_>>();
    let new = new.split_whitespace().collect::<Vec<_>>();
    // Spacing divides no parts, so a change of it alone changes none.
    if old == new {
        return Some(parts.to_vec());
    }
    let owners = word_owners(parts, &old)?;
    let same = |(a, b): &(&&str, &&str)| a == b;
    let head = old.iter().zip(&new).take_while(same).count();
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
            .all(|(old, new)| edge_commas(old) == edge_commas(new) && !bare_word(new).is_empty())
    {
        return None;
    }
    let mut words = Vec::new();
    for (index, owner) in owners.iter().enumerate() {
        if *owner != part {
            continue;
        }
        if changed.contains(&index) {
            words.extend(replacement.get(index - head).map(|word| bare_word(word)));
        } else {
            words.push(bare_word(old[index]));
        }
    }
    // Without its given or family name the hidden parts would become the name.
    if words.is_empty() && matches!(part, FAMILY | GIVEN) {
        return None;
    }
    let mut parts = parts.to_vec();
    parts[part] = Component::new(words.join(" "));
    let refinement = match part {
        FAMILY => Some(SECONDARY_SURNAME),
        SUFFIX => Some(GENERATION),
        _ => None,
    };
    if let Some(refinement) = refinement.and_then(|index| parts.get_mut(index)) {
        *refinement = Component::default();
    }
    Some(parts)
}

/// The component each displayed word comes from. The display name has to show
/// the whole given and family name, in natural or family-first order, and to
/// fit the components in exactly one way.
fn word_owners(parts: &[Component], display: &[&str]) -> Option<Vec<usize>> {
    const OPTIONAL: [usize; 3] = [ADDITIONAL, PREFIX, SUFFIX];
    let mut found: Option<Vec<usize>> = None;
    for order in [NATURAL, FAMILY_FIRST] {
        for hidden in 0..1_usize << OPTIONAL.len() {
            let is_hidden = |part: usize| {
                OPTIONAL
                    .iter()
                    .position(|optional| *optional == part)
                    .is_some_and(|bit| hidden & (1 << bit) != 0)
            };
            let (owners, words): (Vec<usize>, Vec<&str>) = order
                .into_iter()
                .filter(|part| !is_hidden(*part))
                .flat_map(|part| component_words(&parts[part].text).map(move |word| (part, word)))
                .unzip();
            if !words
                .iter()
                .copied()
                .eq(display.iter().map(|word| bare_word(word)))
            {
                continue;
            }
            match &found {
                Some(known) if *known != owners => return None,
                _ => found = Some(owners),
            }
        }
    }
    found
}

/// A component can list several names, divided by commas.
fn component_words(text: &str) -> impl Iterator<Item = &str> {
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
    use super::super::{contact_from_vcard, raw_components, split_content_line, vcard_from_patch};
    use bifrost_types::ContactPatch;

    /// Rename a card and return its N and SORT-STRING lines, unfolded.
    fn rename(version: &str, body: &str, new: Option<&str>) -> Vec<String> {
        let source =
            format!("BEGIN:VCARD\r\nVERSION:{version}\r\n{body}\r\nX-KEEP:1\r\nEND:VCARD\r\n");
        let current = contact_from_vcard("/ab/1.vcf".into(), None, None, &source).unwrap();
        let written = vcard_from_patch(
            &current,
            &source,
            &ContactPatch {
                display_name: Some(new.map(str::to_string)),
                ..ContactPatch::default()
            },
        )
        .expect("a rename does not fail on the server's name");
        let reread = contact_from_vcard("/ab/1.vcf".into(), None, None, &written).unwrap();
        assert_eq!(
            reread.display_name.as_deref(),
            new.filter(|name| !name.trim().is_empty()),
            "{written}"
        );
        written
            .replace("=\r\n", "")
            .replace("\r\n ", "")
            .lines()
            .filter(|line| {
                line.starts_with("N:") || line.starts_with("N;") || line.starts_with("SORT")
            })
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn a_correction_changes_only_its_component() {
        let long = "N:van der Berg;Mary;Jane;;";
        for (fn_line, n, new, expected) in [
            (
                "Ada Lovelace",
                "N:Lovelace;Ada",
                "Ada King",
                "N:King;Ada;;;",
            ),
            (
                "Mary Jane van der Berg",
                long,
                "Maria Jane van der Berg",
                "N:van der Berg;Maria;Jane;;",
            ),
            (
                "Mary Jane van der Berg",
                long,
                "Mary Jane van der Burg",
                "N:van der Burg;Mary;Jane;;",
            ),
            (
                "Mary Jane van der Berg",
                long,
                "Mary van der Berg",
                "N:van der Berg;Mary;;;",
            ),
            // Shown to the user in another order.
            (
                "Lovelace, Ada",
                "N:Lovelace;Ada;;;",
                "King, Ada",
                "N:King;Ada;;;",
            ),
            (
                "Kim Min-jun",
                "N:Kim;Min-jun;;;",
                "Kim Min-ho",
                "N:Kim;Min-ho;;;",
            ),
            // Parts the display name does not show stay, lists included.
            (
                "Jon Smith",
                "N:Smith;Jon;Philip,Paul;Dr.;Jr.,M.D.",
                "John Smith",
                "N:Smith;John;Philip,Paul;Dr.;Jr.,M.D.",
            ),
            // The refinement of a changed family name goes, the other stays.
            (
                "Ada Lovelace",
                "N:Lovelace;Ada;;;III;Lovelace;III",
                "Ada King",
                "N:King;Ada;;;III;;III",
            ),
        ] {
            let body = format!("FN:{}\r\n{n}", fn_line.replace(',', "\\,"));
            assert_eq!(rename("3.0", &body, Some(new)), [expected], "{new}");
        }
    }

    #[test]
    fn any_other_name_is_written_whole() {
        for (fn_line, n, new) in [
            ("Ada Lovelace", "N:Lovelace;Ada;;;", "Grace Hopper"),
            ("Jane Smith", "N:Smith;Jane;Anne;;", "Jane Beth Jones"),
            ("Jane Smith", "N:Smith;Jane;Anne;;", "Smith"),
            (
                "Mary Jane van der Berg",
                "N:van der Berg;Mary;Jane;;",
                "Mary Joan de la Cruz",
            ),
            // More than one component could have changed.
            ("Jane Jane Smith", "N:Smith;Jane;Jane;;", "Jane Smith"),
            ("Kim Kim", "N:Kim;Kim;;;", "Kim Lee"),
            // The display name is not the structured one.
            ("Bob", "N:Smith;Robert;;;", "Bobby"),
            // The comma is the edit.
            ("Smith John", "N:Smith John;;;;", "Smith, John"),
            ("Acme, Inc.", "N:Acme\\, Inc.;;;;", "Acme Inc."),
            ("Acme, Inc.", "N:Acme\\, Inc.;;;;", "Acme, Ltd."),
        ] {
            let body = format!("FN:{}\r\n{n}\r\nSORT-STRING:x", fn_line.replace(',', "\\,"));
            let expected = format!("N:{};;;;", new.replace(',', "\\,"));
            assert_eq!(rename("4.0", &body, Some(new)), [expected], "{new}");
        }
    }

    /// What already agrees with the new name stays as the card has it.
    #[test]
    fn a_structured_name_that_is_not_stale_stays() {
        let names = "N;LANGUAGE=y:Lovelace;Ada;;;";
        let sorted = "N;SORT-AS=\"L,A\":";
        let sort = "SORT-STRING:Lovelace";
        for (body, new, expected) in [
            // Not a rename: every translation stays.
            (
                format!("FN:Ada Lovelace\r\n{names}\r\nN;LANGUAGE=x:Lovelace;Ada\r\n{sort}"),
                "Ada Lovelace",
                vec![names, "N;LANGUAGE=x:Lovelace;Ada", sort],
            ),
            (
                format!("FN:Ada\r\n{names}\r\n{sort}"),
                "Ada Lovelace",
                vec![names],
            ),
            (format!("FN:Ada\r\n{names}"), "Lovelace, Ada", vec![names]),
            // A company card.
            (
                format!("FN:Acme\r\nN:;;;;\r\n{sort}"),
                "Acme Ltd",
                vec!["N:;;;;"],
            ),
            ("FN:Acme".to_string(), "Acme Ltd", vec![]),
            // A sort key of the old name goes even where the parts stay.
            (
                format!("FN:Ada\r\n{sorted}Lovelace;Ada;;;"),
                "Ada Lovelace",
                vec!["N:Lovelace;Ada;;;"],
            ),
            (
                format!("FN:Acme\r\n{sorted};;;;"),
                "Acme Ltd",
                vec!["N:;;;;"],
            ),
            (
                format!("FN:Ada Lovelace\r\n{names}"),
                "Ada  Lovelace",
                vec!["N:Lovelace;Ada;;;"],
            ),
            (
                "FN:Kim Kim\r\nN:Kim;Kim;;;".to_string(),
                "Kim  Kim",
                vec!["N:Kim;Kim;;;"],
            ),
            // A card with no name gets both.
            ("N:;;;;".to_string(), "Ada King", vec!["N:Ada King;;;;"]),
            ("NOTE:x".to_string(), "Ada King", vec!["N:Ada King;;;;"]),
            // One stale line among several.
            (
                "FN:Ada King\r\nN:Lovelace;Ada\r\nN:King;Ada".to_string(),
                "Eda King",
                vec!["N:King;Eda;;;"],
            ),
        ] {
            assert_eq!(rename("4.0", &body, Some(new)), expected, "{body}");
        }
    }

    /// Clearing the name leaves no old one to show or sort by.
    #[test]
    fn clearing_the_name_empties_every_structured_name() {
        for version in ["2.1", "3.0", "4.0"] {
            for new in [None, Some(""), Some("  ")] {
                for body in [
                    "FN:Jane Smith\r\nN:Smith;Jane;;Dr.;\r\nSORT-STRING:Smith",
                    "FN:\r\nN:Smith;Jane\r\nN:;;;;",
                    "FN:  \r\nN:Smith;Jane",
                    "FN:Jane Smith\r\nN;SORT-AS=\"Smith,Jane\":;;;;",
                ] {
                    assert_eq!(rename(version, body, new), ["N:;;;;"], "{body}");
                }
                assert!(rename(version, "FN:Jane\r\nSORT-STRING:J", new).is_empty());
            }
        }
    }

    /// Kept components read back as they were from the N line itself, whatever
    /// the server put in them. Controls no TEXT value can carry are dropped.
    #[test]
    fn kept_components_read_back_from_the_new_line() {
        for (version, n, expected) in [
            (
                "3.0",
                "N:Smith;Jon;a\\;b\\,c,d;\u{b}Dr.;x\\",
                ["Smith", "John", "a;b,c,d", "Dr.", "x\\"],
            ),
            (
                "3.0",
                "N;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:Smith;Jon;=C3=85se=3Bb;;",
                ["Smith", "John", "\u{c5}se;b", "", ""],
            ),
            (
                "2.1",
                "N;QUOTED-PRINTABLE:Smith;Jon;=C3=85se=3Bb;=0BDr.;x=5C",
                ["Smith", "John", "\u{c5}se;b", "Dr.", "x\\"],
            ),
        ] {
            let lines = rename(version, &format!("FN:Jon Smith\r\n{n}"), Some("John Smith"));
            let [line] = lines.as_slice() else {
                panic!("one N line: {lines:?}")
            };
            let mut content = split_content_line(line).unwrap();
            content.encoded_backslash_is_literal = version == "2.1";
            let parts = raw_components(&content.value)
                .into_iter()
                .map(|raw| content.text(raw))
                .collect::<Vec<_>>();
            assert_eq!(parts, expected, "{line}");
        }
    }
}
