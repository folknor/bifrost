//! What a Gmail draft save writes: the stored raw message with the edit in it.
//!
//! A `drafts.update` replaces the whole message. An Outlook user who changes
//! the subject expects the rest to be as it was, so an edit starts from the
//! stored octets and leaves alone what the patch does not name.

use super::super::error;
use super::account_error_for;
use super::compose::refusal;
use bifrost_mime::{BodySection, EditError, HeaderMap};
use bifrost_types::{
    AccountError, AccountOperation, Address, DraftPatch, Protocol, UnsupportedReason,
};
use std::borrow::Cow;

const OP: AccountOperation = AccountOperation::DraftUpdate;

/// The patch with its sender resolved, or `None` if it changes nothing.
pub(super) fn normalize(mut patch: DraftPatch, default_address: &str) -> Option<DraftPatch> {
    patch.from = match (patch.from, patch.identity.take()) {
        (Some(Some(from)), _) => Some(Some(from)),
        (Some(None), _) => Some(Some(Address::bare(default_address))),
        // Users switching to a delegated sender expect the saved From
        // to reflect the newly selected Gmail send-as address.
        (None, Some(identity)) => Some(Some(Address::bare(identity.0))),
        (None, None) => None,
    };
    let edits = patch.body_text.is_some()
        || patch.body_html.is_some()
        || patch.attachments_inline.is_some()
        || !bifrost_mime::patched_header_names(&patch).is_empty();
    edits.then_some(patch)
}

/// The stored message with a [`normalize`]d patch applied.
pub(super) fn edit_draft(
    raw: &[u8],
    mut patch: DraftPatch,
    default_address: &str,
) -> Result<Vec<u8>, AccountError> {
    let edited = edit_content(raw, &mut patch)?;
    edit_headers(&edited, patch, default_address)
}

fn edit_content<'a>(raw: &'a [u8], patch: &mut DraftPatch) -> Result<Cow<'a, [u8]>, AccountError> {
    let files = patch.attachments_inline.take();
    let sections = match (patch.body_text.take(), patch.body_html.take()) {
        (None, None) => {
            return match files {
                None => Ok(Cow::Borrowed(raw)),
                Some(files) => bifrost_mime::replace_files(raw, &files)
                    .map(Cow::Owned)
                    .map_err(edit_error),
            };
        }
        // Nothing of the stored text is left, so it need not be readable.
        (Some(text), Some(html)) => BodySection::compose(text, html),
        (text, html) => {
            let stored = bifrost_mime::stored_sections(raw).map_err(edit_error)?;
            patched_body(stored, text, html)
        }
    };
    bifrost_mime::replace_body(raw, &sections, files.as_deref())
        .map(Cow::Owned)
        .map_err(edit_error)
}

fn edit_headers(
    raw: &[u8],
    mut patch: DraftPatch,
    default_address: &str,
) -> Result<Vec<u8>, AccountError> {
    let stored = HeaderMap::parse(bifrost_mime::split_header_block(raw).header);
    // A draft always names a sender. Resolved first, so that the stored agent
    // and receipt request are held against the sender that is saved.
    if patch.from.is_none() && stored.get_all("From").all(|value| value.trim().is_empty()) {
        patch.from = Some(Some(Address::bare(default_address)));
    }
    // Gmail writes its own Date and Message-ID when they are absent.
    let fields = bifrost_mime::FieldEdit::new(&stored, &patch);
    let mut added = Vec::from_iter(fields.receipt_field().map_err(stamped)?);
    added.extend(bifrost_mime::patched_header_fields(&patch).map_err(stamped)?);
    bifrost_mime::splice_headers(raw, &fields.dropped, &added)
        .map_err(|reason| edit_error(EditError::Stored(reason)))
}

fn edit_error(error: EditError) -> AccountError {
    match error {
        EditError::Render(error) => stamped(error),
        // The message arrived whole, so a retry would bring the same one.
        EditError::Stored(reason) => refusal(OP, UnsupportedReason::DataRepresentation)
            .into_builder()
            .text(bifrost_types::DiagnosticText::user_safe(reason))
            .try_build()
            .expect("valid Gmail draft edit refusal"),
        _ => account_error_for(
            crate::Error::invalid_request(OP, "the stored draft cannot be edited"),
            error::GmailErrorContext::draft(OP),
        ),
    }
}

/// The MIME writer knows neither the provider nor the operation.
fn stamped(error: AccountError) -> AccountError {
    error
        .into_builder()
        .operation(OP)
        .protocol(Protocol::Gmail)
        .try_build()
        .expect("valid Gmail draft edit error")
}

/// The stored body with a patch of either form applied. A new value replaces
/// the whole form, so the user finds what they typed and no leftover section
/// beside it. A cleared form goes from every section, but plain text that an
/// HTML reader sees stays, since the user did not clear that.
pub(super) fn patched_body(
    mut stored: Vec<BodySection>,
    text: Option<Option<String>>,
    html: Option<Option<String>>,
) -> Vec<BodySection> {
    match (text, html) {
        (None, None) => stored,
        (None, Some(Some(html))) => BodySection::compose(BodySection::plain(&stored), Some(html)),
        (Some(Some(text)), None) => vec![BodySection {
            html: BodySection::rich(&stored),
            text: Some(text),
        }],
        (Some(None), None) => {
            if stored.iter().all(|section| section.html.is_none()) {
                return Vec::new();
            }
            for section in &mut stored {
                if section.html.is_some() {
                    section.text = None;
                }
            }
            stored
        }
        (None, Some(None)) => {
            for section in &mut stored {
                section.html = None;
            }
            stored.retain(|section| section.text.is_some());
            stored
        }
        (Some(text), Some(html)) => BodySection::compose(text, html),
    }
}

#[cfg(test)]
#[path = "draft_edit_tests.rs"]
mod tests;
