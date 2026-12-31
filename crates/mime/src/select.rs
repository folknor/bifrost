use bytes::Bytes;

use super::limits::{Defect, MimeLimits};
use super::parse::{MimePart, ParsedMessage, PartBody};

#[derive(Debug, Clone, Default)]
pub struct DecodedBody {
    pub text: Option<String>,
    pub html: Option<String>,
    pub attachments: Vec<DecodedAttachment>,
    pub defects: Vec<Defect>,
}

#[derive(Debug, Clone)]
pub struct DecodedAttachment {
    pub filename: Option<String>,
    pub content_type: String,
    pub content_id: Option<String>,
    pub inline: bool,
    pub size: u64,
    pub data: Option<Bytes>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct SelectOptions {
    pub include_attachment_bytes: bool,
    pub max_body_bytes: Option<usize>,
    pub limits: MimeLimits,
}

impl Default for SelectOptions {
    fn default() -> Self {
        Self {
            include_attachment_bytes: true,
            max_body_bytes: None,
            limits: MimeLimits::default(),
        }
    }
}

// Decide which alternatives contribute before decoding text or copying files.
// A discarded branch must leave no attachments or text decoding defects.
#[derive(Default)]
struct Selection<'a> {
    text: Option<&'a MimePart>,
    html: Option<&'a MimePart>,
    attachments: Vec<&'a MimePart>,
}

pub fn select_body(message: &ParsedMessage) -> DecodedBody {
    select_body_with(message, SelectOptions::default())
}

pub fn select_body_with(message: &ParsedMessage, options: SelectOptions) -> DecodedBody {
    let mut selection = Selection::default();
    let truncated = message.defects.iter().any(is_truncation);
    walk(&message.root, &mut selection, false);
    let mut limits = options.limits;
    if let Some(max) = options.max_body_bytes {
        limits.max_text_bytes = limits.max_text_bytes.min(max);
    }
    let mut defects = Vec::new();
    let mut decode = |part: &MimePart| part.text_with(&limits, &mut defects);
    let text = selection.text.and_then(&mut decode);
    let html = selection.html.and_then(decode);
    let attachments = selection
        .attachments
        .into_iter()
        .map(|part| {
            attachment(
                part,
                html.as_deref(),
                options.include_attachment_bytes,
                truncated,
            )
        })
        .collect();
    DecodedBody {
        text,
        html,
        attachments,
        defects,
    }
}

fn is_truncation(defect: &Defect) -> bool {
    matches!(
        defect,
        Defect::Truncated
            | Defect::UnclosedMultipart
            | Defect::DepthExceeded
            | Defect::PartCountExceeded
            | Defect::HeaderBlockTooLarge
    )
}

fn walk<'a>(part: &'a MimePart, selection: &mut Selection<'a>, force_attachment: bool) {
    // A preview must never come from an attached document or a related
    // resource, even when it contains its own multipart/alternative.
    let force_attachment = force_attachment || part.is_attachment();
    match &part.body {
        // RFC 1847 section 2.2 gives multipart/encrypted a control part
        // and ciphertext. Neither can supply a preview.
        PartBody::Multipart(children)
            if force_attachment || part.content_type.subtype == "encrypted" =>
        {
            for child in children {
                walk(child, selection, true);
            }
        }
        PartBody::Multipart(children) if part.content_type.subtype == "alternative" => {
            // RFC 2046 section 5.1.4 prefers the last supported representation.
            // Keep a branch's inline resources only if it supplies a body.
            for child in children.iter().rev() {
                if selection.text.is_some() && selection.html.is_some() {
                    break;
                }
                // Nested alternatives must see the formats already chosen
                // outside them, or they can keep a superseded HTML image.
                let before = (selection.text.is_some(), selection.html.is_some());
                let files = selection.attachments.len();
                walk(child, selection, false);
                if before == (selection.text.is_some(), selection.html.is_some()) {
                    selection.attachments.truncate(files);
                }
            }
        }
        PartBody::Multipart(children) if part.content_type.subtype == "related" => {
            let start = part
                .content_type
                .param("start")
                .map(|value| value.trim_matches(['<', '>']));
            let root = start
                .and_then(|id| {
                    children
                        .iter()
                        .position(|child| child.content_id.as_deref() == Some(id))
                })
                .unwrap_or(0);
            if let Some(child) = children.get(root) {
                walk(child, selection, false);
            }
            for (index, child) in children.iter().enumerate() {
                if index != root {
                    walk(child, selection, true);
                }
            }
        }
        PartBody::Multipart(children) if part.content_type.subtype == "signed" => {
            if let Some((first, rest)) = children.split_first() {
                walk(first, selection, false);
                for child in rest {
                    walk(child, selection, true);
                }
            }
        }
        PartBody::Multipart(children) => {
            for child in children {
                walk(child, selection, false);
            }
        }
        PartBody::Leaf(_)
            if !force_attachment
                && selection.text.is_none()
                && part.content_type.essence() == "text/plain" =>
        {
            selection.text = Some(part);
        }
        PartBody::Leaf(_)
            if !force_attachment
                && selection.html.is_none()
                && part.content_type.essence() == "text/html" =>
        {
            selection.html = Some(part);
        }
        PartBody::Leaf(_) | PartBody::Embedded { .. } => selection.attachments.push(part),
    }
}

fn attachment(
    part: &MimePart,
    html: Option<&str>,
    include_bytes: bool,
    truncated: bool,
) -> DecodedAttachment {
    let (size, data) = match &part.body {
        PartBody::Leaf(bytes) => (
            bytes.len(),
            include_bytes.then(|| Bytes::copy_from_slice(bytes)),
        ),
        PartBody::Embedded { raw, .. } => (raw.len(), include_bytes.then(|| raw.clone())),
        PartBody::Multipart(_) => unreachable!("walk expands multipart attachments"),
    };
    // A cid reference only fills in for an absent disposition.
    let inline = part.disposition == "inline"
        || (part.disposition.is_empty()
            && html
                .zip(part.content_id.as_deref())
                .is_some_and(|(body, id)| contains_cid(body, id)));
    DecodedAttachment {
        filename: part.filename.clone(),
        content_type: part.content_type.essence(),
        content_id: part.content_id.clone(),
        inline,
        size: size as u64,
        data,
        truncated,
    }
}

/// Selection rule 9: the `cid:` SCHEME is matched case-insensitively, the id
/// itself exactly (RFC 2392 leaves the id case-sensitive).
fn contains_cid(html: &str, id: &str) -> bool {
    html.match_indices(id).any(|(index, _)| {
        index >= 4
            && html
                .get(index - 4..index)
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("cid:"))
    })
}

#[cfg(test)]
#[path = "select_tests.rs"]
mod tests;
