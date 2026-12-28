//! Which entries of a merged person are the contact's own.
//!
//! People merges the entries of the saved contact and of linked profiles into
//! one array and promises no order. Only the contact's are the user's to see
//! as theirs and to change.
//! <https://developers.google.com/people/api/rest/v1/people#FieldMetadata>

use crate::people::types::FieldMetadata;

/// Whether the entry is the saved contact's rather than a profile's.
pub(super) fn is_own(metadata: Option<&FieldMetadata>) -> bool {
    member(metadata, "type").is_none_or(|kind| kind == "CONTACT")
}

pub(super) fn is_primary(metadata: Option<&FieldMetadata>) -> bool {
    metadata
        .and_then(|metadata| metadata.primary)
        .unwrap_or(false)
}

/// The entry of the contact's own to show, and so to edit, where a contact
/// has one. The source id settles two `CONTACT` sources the same way on every
/// read, so the one edited is the one the user was shown.
pub(super) fn own<T>(
    entries: Option<&[T]>,
    metadata: fn(&T) -> Option<&FieldMetadata>,
    has_text: fn(&T) -> bool,
) -> Option<&T> {
    entries
        .unwrap_or_default()
        .iter()
        .filter(|entry| is_own(metadata(entry)) && has_text(entry))
        .min_by_key(|entry| {
            let metadata = metadata(entry);
            (
                member(metadata, "type").is_none(),
                !is_primary(metadata),
                member(metadata, "id").unwrap_or_default(),
            )
        })
}

fn member<'a>(metadata: Option<&'a FieldMetadata>, member: &str) -> Option<&'a str> {
    metadata?.source_member(member)
}
