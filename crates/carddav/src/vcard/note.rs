//! Writes a submitted note onto the NOTE lines of a card.
//!
//! A card can have several, and the shared card shows the last one with text.
//! An edit touches that line alone, as on JMAP: a user who corrects or clears
//! the note on the screen did not ask to lose one never shown.

use std::collections::HashSet;

use super::entries::{Head, ListEdit, is_derived, rewrite_text};
use super::{
    LineGroup, LineWriter, VCardVersion, VCardWriteError, insertion_point, lf_line_breaks,
    line_group_prefix, property_is, read_line,
};

const FIELD: &str = "notes";

/// `None` leaves the lines as they are.
pub(super) fn edit_note(
    groups: &[LineGroup<'_>],
    new: Option<Option<&str>>,
    version: VCardVersion,
) -> Result<Option<ListEdit>, VCardWriteError> {
    let Some(new) = new else {
        return Ok(None);
    };
    let shown = groups
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, group)| !group.nested && property_is(&group.logical, "NOTE"))
        .find_map(|(index, group)| {
            let line = read_line(&group.logical, version)?;
            let text = line.text(&line.value);
            (!text.is_empty()).then_some((index, group, line, text))
        });
    // A form sends CRLF for the line breaks a read shows as LF.
    let new = lf_line_breaks(new.unwrap_or_default());
    let old = shown.as_ref().map(|(_, _, _, text)| lf_line_breaks(text));
    if new == old.unwrap_or_default() {
        return Ok(None);
    }

    let mut replaced = HashSet::new();
    let mut lines = LineWriter::new(version);
    match shown {
        None => lines.text(FIELD_NAME, FIELD, &[&new])?,
        Some((index, _, line, _)) if is_derived(&line) => {
            // The line has to stay. A new note is shown in its place only
            // when it can go after it, which a cut-off line prevents.
            if new.is_empty() || index >= insertion_point(groups) {
                return Err(VCardWriteError {
                    field: FIELD,
                    reason: "are a derived property, which cannot be changed",
                });
            }
            lines.text(FIELD_NAME, FIELD, &[&new])?;
        }
        Some((index, group, line, text)) => {
            replaced.insert(index);
            if !new.is_empty() {
                let name = line_group_prefix(&group.logical).map_or_else(
                    || FIELD_NAME.to_string(),
                    |prefix| format!("{prefix}.{FIELD_NAME}"),
                );
                let head = Head::new(name, line.raw_params(&group.logical).collect());
                rewrite_text(FIELD, (&text, &new), &line, &head, &mut lines)?;
            }
        }
    }
    Ok(Some(ListEdit {
        replaced,
        out: lines.out,
    }))
}

const FIELD_NAME: &str = "NOTE";

#[cfg(test)]
mod tests {
    use super::super::{contact_from_vcard, vcard_from_patch};
    use bifrost_types::ContactPatch;

    /// `None` when nothing is written.
    fn edit(body: &str, new: Option<&str>) -> Result<Option<String>, super::VCardWriteError> {
        let source = format!("BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\n{body}END:VCARD\r\n");
        let Ok(current) = contact_from_vcard("/ab/1.vcf".into(), None, None, &source) else {
            panic!("the card reads: {source}");
        };
        let patch = ContactPatch {
            notes: Some(new.map(str::to_string)),
            ..ContactPatch::default()
        };
        Ok(vcard_from_patch(&current, &source, &patch)?.map(|written| {
            written
                .replace("BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\n", "")
                .replace("END:VCARD\r\n", "")
        }))
    }

    #[test]
    fn only_the_note_shown_is_edited() {
        let hidden = "NOTE;LANGUAGE=fr:un\r\n";
        let shown = "a.NOTE;LANGUAGE=en;AUTHOR=\"x:y\":one\\ntwo\r\n";
        let body = format!("{hidden}{shown}NOTE:\r\na.X-ABLabel:L\r\n");
        for same in ["one\ntwo", "one\r\ntwo"] {
            assert_eq!(edit(&body, Some(same)), Ok(None));
        }
        assert_eq!(
            edit(&body, Some("three")),
            Ok(Some(format!(
                "{hidden}NOTE:\r\na.X-ABLabel:L\r\na.NOTE;LANGUAGE=en;AUTHOR=\"x:y\":three\r\n"
            )))
        );
        for clear in [None, Some("")] {
            assert_eq!(
                edit(&body, clear),
                Ok(Some(format!("{hidden}NOTE:\r\n"))),
                "the label goes with its note"
            );
            assert_eq!(edit("NOTE:\r\n", clear), Ok(None));
        }
        assert_eq!(edit("", Some("a")), Ok(Some("NOTE:a\r\n".into())));
    }

    #[test]
    fn a_derived_note_is_never_written() {
        let derived = "NOTE;DERIVED=true:one\r\n";
        assert!(edit(derived, None).is_err());
        assert_eq!(
            edit(derived, Some("two")),
            Ok(Some(format!("{derived}NOTE:two\r\n")))
        );
        let cut_off = "NOTE;DERIVED=true;ENCODING=QUOTED-PRINTABLE:one=\r\n";
        assert!(edit(cut_off, Some("two")).is_err());
    }
}
