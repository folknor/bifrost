//! Writes a submitted note onto the NOTE lines of a card.
//!
//! A card can have several, and the shared card shows the last one with text.
//! An edit touches that line alone, as on JMAP: a user who corrects or clears
//! the note on the screen did not ask to lose one never shown.

use bifrost_types::ContactNoteEdit;
use std::collections::HashSet;

use super::entries::{Head, LineIds, ListEdit, is_derived, rewrite_text};
use super::{
    LineGroup, LineWriter, VCardVersion, VCardWriteError, insertion_point, lf_line_breaks,
    line_group_prefix, property_is, read_line,
};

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
    // A corrected line gets a new id, so a save made twice finds its own work
    // by the text: the note the contact shows, its last one, has it already
    // and the user asked for no more. A server can also spell the line
    // otherwise in a listing, and saving an unedited form has to change
    // nothing.
    //
    // A note that isn't shown does not count, since it can be another one. So
    // the repeat conflicts when somebody added a later note in between. A
    // parameter on our line would tell the two apart, but it would stay in the
    // user's card, where every other client sees it. An Outlook user expects
    // no private bookkeeping there, and that the contact changed is true.
    let mut displays_new = false;
    let mut last_note = None;
    // Whether a note after the one named has the text.
    let mut new_follows = false;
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
        let is_new = lf_line_breaks(&text) == new;
        displays_new = is_new;
        last_note = Some(index);
        if edit.id().is_none_or(|target| target == &id) {
            matched_line = Some(group.logical.as_ref());
            shown = Some((index, group, line, text));
            new_follows = false;
        } else if matched_line == Some(group.logical.as_ref()) && !is_new {
            // The read always picked the last copy. A new identical line
            // would inherit this id on a retry if we removed its predecessor.
            return Err(NOTE_GONE);
        } else {
            new_follows |= is_new;
        }
    }
    if let Some((index, _, _, text)) = &shown {
        if lf_line_breaks(text) == new {
            return Ok(None);
        }
        // A later cut-off note must stay after the insertion point. Saving
        // a correction before it would still show the other client's note
        // and make a retry conflict. Clearing the named line is safe.
        if !new.is_empty()
            && !displays_new
            && last_note.is_some_and(|last| last > *index && last >= insertion_point(groups))
        {
            return Err(NOTE_GONE);
        }
    } else if new.is_empty() || displays_new {
        return Ok(None);
    } else if edit.id().is_some() {
        // Never put a correction on a different note after a concurrent edit.
        return Err(NOTE_GONE);
    }

    let mut replaced = HashSet::new();
    let mut lines = LineWriter::new(version);
    match shown {
        None => lines.text(FIELD_NAME, FIELD, &[&new])?,
        Some((index, _, line, _)) if is_derived(&line) => {
            // The line has to stay. A new note is shown in its place only
            // when it can go after it, which a cut-off line prevents.
            if displays_new {
                return Ok(None);
            }
            // This id still names its line after the note was added, so the
            // equal one can be our own from an earlier save. A second copy is
            // worse than having the user look at the contact again.
            if new_follows {
                return Err(NOTE_GONE);
            }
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
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nNOTE:x\r\nNOTE:y\r\nNOTE:changed\r\nEND:VCARD\r\n"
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
    fn a_later_cut_off_note_cannot_hide_a_correction() {
        let read = |body: &str| contact_from_vcard("/ab/1".into(), None, None, body).unwrap();
        let source = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nNOTE:old\r\nEND:VCARD\r\n";
        let mut note = read(source).notes.unwrap();
        let clear = ContactPatch {
            notes: Some(ContactNoteEdit::Clear(note.id.clone().unwrap())),
            ..Default::default()
        };
        note.text = "changed".into();
        let change = ContactPatch {
            notes: Some(ContactNoteEdit::Set(note)),
            ..Default::default()
        };
        let later = source.replace("END:", "NOTE;ENCODING=QUOTED-PRINTABLE:later=\r\nEND:");
        assert_eq!(
            vcard_from_patch(&read(&later), &later, &clear),
            Ok(Some(later.replace("NOTE:old\r\n", "")))
        );
        let mut correction = read(&later).notes.unwrap();
        correction.text = "fixed".into();
        let fix = ContactPatch {
            notes: Some(ContactNoteEdit::Set(correction)),
            ..Default::default()
        };
        let fixed = vcard_from_patch(&read(&later), &later, &fix)
            .unwrap()
            .unwrap();
        assert_eq!(read(&fixed).notes.unwrap().text, "fixed");
        assert_eq!(
            vcard_from_patch(&read(&later), &later, &change),
            Err(super::NOTE_GONE)
        );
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
        let corrected = vcard_from_patch(&read("/a/1", source), source, &change)
            .unwrap()
            .unwrap();
        assert_eq!(
            vcard_from_patch(&read("/a/1", &corrected), &corrected, &change),
            Ok(None)
        );
        // Somebody added a note between the save and its repeat.
        let later = corrected.replace("END:", "NOTE:later\r\nEND:");
        assert_eq!(
            vcard_from_patch(&read("/a/1", &later), &later, &change),
            Err(super::NOTE_GONE)
        );
    }

    #[test]
    fn a_repeated_correction_of_a_derived_note_adds_no_second_copy() {
        let read = |body: &str| contact_from_vcard("/ab/1".into(), None, None, body).unwrap();
        let source =
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ada\r\nNOTE;DERIVED=true:one\r\nEND:VCARD\r\n";
        let mut note = read(source).notes.unwrap();
        note.text = "two".into();
        let change = ContactPatch {
            notes: Some(ContactNoteEdit::Set(note)),
            ..Default::default()
        };
        // A note somebody else added does not stand in the way.
        let other = source.replace("END:", "NOTE:three\r\nEND:");
        let after = vcard_from_patch(&read(&other), &other, &change)
            .unwrap()
            .unwrap();
        assert_eq!(read(&after).notes.unwrap().text, "two");
        assert_eq!(vcard_from_patch(&read(&after), &after, &change), Ok(None));
        // One added after ours hides it.
        let later = after.replace("END:", "NOTE:four\r\nEND:");
        assert_eq!(
            vcard_from_patch(&read(&later), &later, &change),
            Err(super::NOTE_GONE)
        );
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
