//! The name a structured name (N) shows, and what a new display name does to
//! the N a card already has.
//!
//! `bifrost_types::contact::name` decides which parts a rename touches. A name
//! that is none of the old one's parts goes whole into the family part, as on a
//! created card.

use bifrost_types::contact::name::{NameEdit, NamePart, NamePartKind, compose, edit};

use super::component::{self, Component};
use super::{ContentLine, LineWriter, VCardVersion, VCardWriteError, has_text};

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

/// The name the components of an N line show, if they show any. A card without
/// a display name of its own shows the last N line that has one.
pub(super) fn display<T: AsRef<str>>(parts: &[T]) -> Option<String> {
    Some(compose(&name_parts(parts))).filter(|name| has_text(name))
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
        .map(|line| component::components(line, version, COMPONENTS))
        .filter(|parts| parts.iter().any(|part| has_text(&part.text)))
        .collect::<Vec<_>>();
    // SORT-AS spells the old name for sorting, on an empty N too, so a line
    // that has it never stays as it is.
    let sorts_apart = lines
        .iter()
        .any(|line| line.param("SORT-AS").next().is_some());
    if names.is_empty() {
        // Nothing in the card holds the old name. Company cards carry an empty
        // N on purpose, so only a card that had no name at all gets one.
        if current.is_none() && !new.is_empty() {
            return Some(whole(new));
        }
        return sorts_apart.then(|| whole(""));
    }
    if new.is_empty() {
        return Some(whole(""));
    }
    if names.iter().all(|parts| spells(parts, new)) {
        return names
            .into_iter()
            .rfind(|parts| sorts_apart && spells(parts, new));
    }
    // The one a read shows. A later line can hold only parts it does not.
    let edited = names
        .iter()
        .rfind(|parts| display(parts).is_some())
        .zip(current)
        .and_then(|(parts, current)| corrected(parts, current, new));
    Some(edited.unwrap_or_else(|| whole(new)))
}

pub(super) fn append(lines: &mut LineWriter, parts: &[Component]) -> Result<(), VCardWriteError> {
    component::append(lines, "N", "display name", parts)
}

fn whole(name: &str) -> Vec<Component> {
    let mut parts = vec![Component::default(); COMPONENTS];
    parts[FAMILY].text = name.to_string();
    parts
}

/// Whether the parts already spell `name`.
fn spells(parts: &[Component], name: &str) -> bool {
    edit(&name_parts(parts), None, None, name) == NameEdit::Keep
}

fn name_parts<T: AsRef<str>>(parts: &[T]) -> Vec<NamePart<'_>> {
    KINDS
        .into_iter()
        .zip(parts)
        .map(|(kind, part)| NamePart {
            kind,
            text: part.as_ref(),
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
    parts[index] = Component::new(text);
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
    use super::super::{
        contact_from_vcard, directory_from_vcard, raw_components, split_content_line,
        vcard_from_patch,
    };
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
        .expect("a rename does not fail on the server's name")
        .unwrap_or_else(|| source.clone());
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

    #[test]
    fn crlf_from_a_form_preserves_name_translations_and_sort_keys() {
        let source = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN;LANGUAGE=fr:Entreprise\r\n\
                      FN;LANGUAGE=en:Acme\\nResearch\r\nSORT-STRING:Acme\r\nEND:VCARD\r\n";
        let current = contact_from_vcard("/ab/1.vcf".into(), None, None, source).unwrap();
        assert_eq!(current.display_name.as_deref(), Some("Acme\nResearch"));
        let patch = ContactPatch {
            display_name: Some(Some("Acme\r\nResearch".into())),
            ..Default::default()
        };
        assert_eq!(vcard_from_patch(&current, source, &patch), Ok(None));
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
            // An N of spaces is an empty one too.
            (
                "FN:Acme\r\nN;LANGUAGE=en: ;;;;".to_string(),
                "Acme Ltd",
                vec!["N;LANGUAGE=en: ;;;;"],
            ),
            // A card with no name gets both.
            (
                "FN:\r\nN: ;;;;".to_string(),
                "Ada King",
                vec!["N:Ada King;;;;"],
            ),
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

    /// A blank name line hides no name, so a form that was shown the contact
    /// does not clear it by saving, and a rename edits the line that was shown.
    #[test]
    fn a_blank_name_line_hides_no_name() {
        let several = "FN;QUOTED-PRINTABLE:=20=09\r\nN:Brown;Alice;;;\r\nN:Smith;Jane;Anne;;\r\n\
            N:;;;;;Garcia;III\r\nN;QUOTED-PRINTABLE:=20;;;;";
        for version in ["2.1", "3.0", "4.0"] {
            for (body, shown) in [
                (several, Some("Jane Anne Smith")),
                ("FN:  \r\nN:Smith;Jane;Anne;;", Some("Jane Anne Smith")),
                ("FN:\r\nN:Smith;Jane\r\nN:;;;;", Some("Jane Smith")),
                ("FN:Jane\r\nFN: \r\nN:Smith;Jane", Some("Jane")),
                ("FN: \r\nN: ;;;;", None),
            ] {
                let source = format!(
                    "BEGIN:VCARD\r\nVERSION:{version}\r\n{body}\r\nEMAIL:a@x\r\nEND:VCARD\r\n"
                );
                let current = contact_from_vcard("/ab/1.vcf".into(), None, None, &source).unwrap();
                assert_eq!(current.display_name.as_deref(), shown, "{source}");
                let directory = directory_from_vcard(&source).unwrap().unwrap();
                assert_eq!(directory.display_name.as_deref(), shown, "{source}");
                let unedited = ContactPatch {
                    display_name: Some(current.display_name.clone()),
                    ..ContactPatch::default()
                };
                assert_eq!(vcard_from_patch(&current, &source, &unedited), Ok(None));
            }
            assert_eq!(
                rename(version, several, Some("Jane Anne Jones")),
                ["N:Jones;Jane;Anne;;"]
            );
            assert_eq!(rename(version, several, None), ["N:;;;;"]);
        }
    }

    /// A nameless contact stays as it is when a form sends its blank name back.
    #[test]
    fn a_blank_name_changes_no_card_without_one() {
        for body in ["FN:\r\nN:;;;;", "N:;", "FN:  ", "TEL:1"] {
            let source = format!("BEGIN:VCARD\r\nVERSION:3.0\r\n{body}\r\nEND:VCARD\r\n");
            let current = contact_from_vcard("/ab/1.vcf".into(), None, None, &source).unwrap();
            for name in [None, Some(String::new()), Some("  ".to_string())] {
                let patch = ContactPatch {
                    display_name: Some(name),
                    ..ContactPatch::default()
                };
                assert_eq!(vcard_from_patch(&current, &source, &patch), Ok(None));
            }
        }
    }

    /// FN is one text, so its semicolons are part of a name.
    #[test]
    fn a_name_of_separators_is_cleared() {
        let source = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:;\r\nEND:VCARD\r\n";
        let current = contact_from_vcard("/ab/1.vcf".into(), None, None, source).unwrap();
        let patch = ContactPatch {
            display_name: Some(None),
            ..ContactPatch::default()
        };
        assert_eq!(
            vcard_from_patch(&current, source, &patch),
            Ok(Some(source.replace("FN:;", "FN:")))
        );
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
