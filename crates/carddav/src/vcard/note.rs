//! Writes a submitted note onto the NOTE lines of a card.
//!
//! A card can have several, and the shared card shows the last one with text.
//! An edit touches that line alone, as on JMAP: a user who corrects or clears
//! the note on the screen did not ask to lose one never shown.

use bifrost_types::{ContactEntryId, ContactNoteEdit};
use std::collections::HashSet;

use super::entries::{Head, LineIds, ListEdit, is_derived, rewrite_text};
use super::{
    LineGroup, LineWriter, VCardVersion, VCardWriteError, insertion_point, lf_line_breaks,
    line_group_prefix, property_is, read_line,
};

// A changed vCard line gets a different id. Where another client has added a
// note since, only our own correction marker and the requested text together
// identify a retry. A hidden note with equal text must never stand in for the
// user's missing note.
const EDIT: &str = "X-BIFROST-EDIT";

fn marker(id: &ContactEntryId, text: &str) -> String {
    ContactEntryId::new(&[id.as_str(), text])
        .as_str()
        .to_owned()
}

const FIELD: &str = "notes";

pub(crate) const NOTE_GONE: VCardWriteError = VCardWriteError {
    field: FIELD,
    reason: "no longer identify the original note",
};

/// `None` leaves the lines as they are.
pub(super) fn edit_note(
    groups: &[LineGroup<'_>],
    owner: &str,
    edit: Option<&ContactNoteEdit>,
    version: VCardVersion,
) -> Result<Option<ListEdit>, VCardWriteError> {
    let Some(edit) = edit else { return Ok(None) };
    let new = lf_line_breaks(edit.text().unwrap_or_default());
    // Empty text clears only a named note. An empty new row cannot
    // authorize a deletion, even if a note appeared since the form opened.
    if new.is_empty() && edit.id().is_none() {
        return Ok(None);
    }
    let mut ids = LineIds::new(owner);
    let mut shown = None;
    let token = edit.id().map(|id| marker(id, &new));
    let mut already_written = false;
    // Whether the note the contact shows, its last one, has the text already.
    // The user asked for no more, whichever line holds it: a server can spell
    // the line otherwise in a listing, and saving an unedited form has to
    // change nothing. A note that isn't shown does not count.
    let mut displays_new = false;
    let mut matched_line: Option<&str> = None;
    // Mint in read order, including duplicate lines. A clear of the last
    // duplicate must not select the preceding one on a retry.
    for (index, group) in groups.iter().enumerate() {
        if group.nested || !property_is(&group.logical, FIELD_NAME) {
            continue;
        }
        let Some(line) = read_line(&group.logical, version) else {
            continue;
        };
        let text = line.text(&line.value);
        if text.is_empty() {
            continue;
        }
        let id = ids.mint(&group.logical, &line);
        displays_new = lf_line_breaks(&text) == new;
        if edit.id().is_none_or(|target| target == &id) {
            matched_line = Some(group.logical.as_ref());
            shown = Some((index, group, line, text));
            already_written = false;
        } else if matched_line == Some(group.logical.as_ref()) && lf_line_breaks(&text) != new {
            // The read always picked the last copy. A new identical line
            // would inherit this id on a retry if we removed its predecessor.
            return Err(NOTE_GONE);
        } else {
            already_written |= token.as_deref().is_some_and(|token| {
                line.param(EDIT).any(|value| value == token) && lf_line_breaks(&text) == new
            });
        }
    }
    if let Some((_, _, _, text)) = &shown {
        if lf_line_breaks(text) == new {
            return Ok(None);
        }
    } else if new.is_empty() || already_written || displays_new {
        return Ok(None);
    } else if edit.id().is_some() {
        // Never put a correction on a different note after a concurrent edit.
        return Err(NOTE_GONE);
    }

    let mut replaced = HashSet::new();
    let mut lines = LineWriter::new(version);
    let parameter = token.map(|token| format!("{EDIT}={token}"));
    match shown {
        None => lines.text(FIELD_NAME, FIELD, &[&new])?,
        Some((index, _, line, _)) if is_derived(&line) => {
            // The line has to stay. A new note is shown in its place only
            // when it can go after it, which a cut-off line prevents.
            if already_written || displays_new {
                return Ok(None);
            }
            if new.is_empty() || index >= insertion_point(groups) {
                return Err(VCardWriteError {
                    field: FIELD,
                    reason: "are a derived property, which cannot be changed",
                });
            }
            let name =
                parameter.map_or_else(|| FIELD_NAME.to_owned(), |p| format!("{FIELD_NAME};{p}"));
            lines.text(&name, FIELD, &[&new])?;
        }
        Some((index, group, line, text)) => {
            replaced.insert(index);
            if !new.is_empty() {
                let name = line_group_prefix(&group.logical).map_or_else(
                    || FIELD_NAME.to_string(),
                    |prefix| format!("{prefix}.{FIELD_NAME}"),
                );
                let mut params = line
                    .raw_params(&group.logical)
                    .filter(|(name, _)| *name != EDIT)
                    .collect::<Vec<_>>();
                if let Some(parameter) = &parameter {
                    params.push((EDIT, parameter.as_str()));
                }
                let head = Head::new(name, params);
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
    use bifrost_types::{ContactNoteEdit, ContactPatch};

    /// `None` when nothing is written.
    fn edit(body: &str, new: Option<&str>) -> Result<Option<String>, super::VCardWriteError> {
        let source = format!("BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\n{body}END:VCARD\r\n");
        let Ok(current) = contact_from_vcard("/ab/1.vcf".into(), None, None, &source) else {
            panic!("the card reads: {source}");
        };
        let patch = ContactPatch {
            notes: match new {
                Some(text) => Some(ContactNoteEdit::Set(bifrost_types::ContactNote {
                    id: current.notes.as_ref().and_then(|note| note.id.clone()),
                    text: text.into(),
                })),
                None => current
                    .notes
                    .as_ref()
                    .and_then(|note| note.id.clone())
                    .map(ContactNoteEdit::Clear),
            },
            ..ContactPatch::default()
        };
        Ok(vcard_from_patch(&current, &source, &patch)?.map(|written| {
            let mut written = written.replace("\r\n ", "");
            if let (Some(id), Some(text)) =
                (current.notes.as_ref().and_then(|n| n.id.as_ref()), new)
                && !text.is_empty()
            {
                let param = format!(";{}={}", super::EDIT, super::marker(id, text));
                assert!(written.contains(&param));
                written = written.replacen(&param, "", 1);
            }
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
    fn clearing_by_id_survives_an_insert_and_a_retry() {
        let read = |body: &str| contact_from_vcard("/ab/1.vcf".into(), None, None, body).unwrap();
        let source = "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nNOTE:x\r\nNOTE:x\r\nEND:VCARD\r\n";
        let note = read(source).notes.unwrap();
        let patch = ContactPatch {
            notes: Some(ContactNoteEdit::Clear(note.id.unwrap())),
            ..Default::default()
        };
        let ambiguous = source.replace("END:", "NOTE:x\r\nEND:");
        assert_eq!(
            vcard_from_patch(&read(&ambiguous), &ambiguous, &patch),
            Err(super::NOTE_GONE)
        );
        let inserted = source.replace("END:", "NOTE:y\r\nEND:");
        let mut correction = read(source).notes.unwrap();
        correction.text = "changed".into();
        let change = ContactPatch {
            notes: Some(ContactNoteEdit::Set(correction)),
            ..Default::default()
        };
        let corrected = vcard_from_patch(&read(&inserted), &inserted, &change)
            .unwrap()
            .unwrap();
        assert_eq!(
            corrected,
            format!(
                "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nNOTE:x\r\nNOTE:y\r\nNOTE;X-BIFROST-EDIT={}:changed\r\nEND:VCARD\r\n",
                super::marker(change.notes.as_ref().unwrap().id().unwrap(), "changed")
            )
        );
        assert_eq!(
            vcard_from_patch(&read(&corrected), &corrected, &change),
            Ok(None)
        );
        let after = vcard_from_patch(&read(&inserted), &inserted, &patch)
            .unwrap()
            .unwrap();
        assert_eq!(
            after,
            source.replacen("NOTE:x\r\nEND:", "NOTE:y\r\nEND:", 1)
        );
        assert_eq!(vcard_from_patch(&read(&after), &after, &patch), Ok(None));
        let derived = read(&source.replace("NOTE:", "NOTE;DERIVED=true:"))
            .notes
            .unwrap();
        assert!(derived.id.unwrap().is_read_only());
    }

    #[test]
    fn matching_text_does_not_identify_the_note() {
        let read =
            |url: &str, body: &str| contact_from_vcard(url.into(), None, None, body).unwrap();
        let source =
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nNOTE:new\r\nNOTE:old\r\nEND:VCARD\r\n";
        let mut note = read("/a/1", source).notes.unwrap();
        let clear = ContactPatch {
            notes: Some(ContactNoteEdit::Clear(note.id.clone().unwrap())),
            ..Default::default()
        };
        assert_eq!(
            vcard_from_patch(&read("/b/1", source), source, &clear),
            Ok(None)
        );
        note.text = "new".into();
        let change = ContactPatch {
            notes: Some(ContactNoteEdit::Set(note)),
            ..Default::default()
        };
        // The user's note became another text, and the equal one is not shown.
        let other = source.replace("NOTE:old\r\n", "NOTE:other\r\n");
        assert_eq!(
            vcard_from_patch(&read("/a/1", &other), &other, &change),
            Err(super::NOTE_GONE)
        );
        // The contact shows what the user asked for.
        let gone = source.replace("NOTE:old\r\n", "");
        assert_eq!(
            vcard_from_patch(&read("/a/1", &gone), &gone, &change),
            Ok(None)
        );
        // So does a retry of our correction where the server drops the marker.
        let stripped = source.replace("NOTE:old\r\n", "NOTE:new\r\n");
        assert_eq!(
            vcard_from_patch(&read("/a/1", &stripped), &stripped, &change),
            Ok(None)
        );
    }

    #[test]
    fn a_later_unrelated_note_does_not_swallow_a_derived_correction() {
        let read = |body: &str| contact_from_vcard("/ab/1".into(), None, None, body).unwrap();
        let source =
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nNOTE;DERIVED=true:one\r\nEND:VCARD\r\n";
        let mut note = read(source).notes.unwrap();
        note.text = "two".into();
        let change = ContactPatch {
            notes: Some(ContactNoteEdit::Set(note)),
            ..Default::default()
        };
        let concurrent = source.replace("END:", "NOTE:two\r\nNOTE:three\r\nEND:");
        let after = vcard_from_patch(&read(&concurrent), &concurrent, &change)
            .unwrap()
            .unwrap();
        assert_eq!(read(&after).notes.unwrap().text, "two");
        assert!(after.contains("NOTE:two\r\nNOTE:three\r\n"));
        assert_eq!(vcard_from_patch(&read(&after), &after, &change), Ok(None));
    }

    #[test]
    fn a_derived_note_is_never_written() {
        let derived = "NOTE;DERIVED=true:one\r\n";
        assert!(edit(derived, None).is_err());
        assert_eq!(
            edit(derived, Some("two")),
            Ok(Some(format!("{derived}NOTE:two\r\n")))
        );
        let body = format!("NOTE:two\r\n{derived}");
        assert_eq!(
            edit(&body, Some("two")),
            Ok(Some(format!("{body}NOTE:two\r\n")))
        );
        let cut_off = "NOTE;DERIVED=true;ENCODING=QUOTED-PRINTABLE:one=\r\n";
        assert!(edit(cut_off, Some("two")).is_err());
    }
}
