//! What a new display name does to the structured name (N) a card already has.
//!
//! `bifrost_types::contact::name` decides which parts a rename touches. A name
//! that is none of the old one's parts goes whole into the family part, as on a
//! created card.

use bifrost_types::contact::name::{NameEdit, NamePart, NamePartKind, edit};

use super::{
    ContentLine, LineWriter, VCardVersion, VCardWriteError, escape_text, raw_components,
    writable_text,
};

const FAMILY: usize = 0;
const SUFFIX: usize = 4;
/// The components of N, in its order.
const KINDS: [NamePartKind; 5] = [
    NamePartKind::Family,
    NamePartKind::Given,
    NamePartKind::Middle,
    NamePartKind::Prefix,
    NamePartKind::Suffix,
];
const COMPONENTS: usize = KINDS.len();
// RFC 9554 repeats parts of the family name and the suffix here.
const SECONDARY_SURNAME: usize = 5;
const GENERATION: usize = 6;

#[derive(Debug, Clone, Default)]
pub(super) struct Component {
    text: String,
    /// The untouched wire text, where it can be written again as it is. It
    /// keeps a list of names a list.
    wire: Option<String>,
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
    if populated.all(|parts| spells(parts, new)) {
        return names
            .into_iter()
            .rfind(|parts| sorts_apart && spells(parts, new));
    }
    // The last N is the one a read shows.
    let edited = names
        .last()
        .zip(current)
        .and_then(|(parts, current)| corrected(parts, current, new));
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

/// Whether the parts already spell `name`.
fn spells(parts: &[Component], name: &str) -> bool {
    edit(&name_parts(parts), None, None, name) == NameEdit::Keep
}

fn name_parts(parts: &[Component]) -> Vec<NamePart<'_>> {
    KINDS
        .into_iter()
        .zip(parts)
        .map(|(kind, part)| NamePart {
            kind,
            text: &part.text,
        })
        .collect()
}

/// The components after a rename that leaves some of them as they are, or
/// `None` when the whole name is new.
fn corrected(parts: &[Component], current: &str, new: &str) -> Option<Vec<Component>> {
    let (index, text) = match edit(&name_parts(parts), None, Some(current), new) {
        NameEdit::Unchanged | NameEdit::Keep => return Some(parts.to_vec()),
        NameEdit::Part { index, text } => (index, text),
        _ => return None,
    };
    let mut parts = parts.to_vec();
    parts[index] = Component { text, wire: None };
    let refinement = match index {
        FAMILY => Some(SECONDARY_SURNAME),
        SUFFIX => Some(GENERATION),
        _ => None,
    };
    if let Some(refinement) = refinement.and_then(|index| parts.get_mut(index)) {
        *refinement = Component::default();
    }
    Some(parts)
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
