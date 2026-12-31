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
// A discarded branch must leave no inline resources or text decoding defects.
#[derive(Default)]
struct Selection<'a> {
    text: Option<&'a MimePart>,
    html: Option<&'a MimePart>,
    /// The formats a later sibling of an enclosing alternative supplies.
    outside: Formats,
    attachments: Vec<&'a MimePart>,
}

#[derive(Clone, Copy, Default)]
struct Formats {
    text: bool,
    html: bool,
}

impl Formats {
    fn supersedes(self, part: &MimePart) -> bool {
        part.content_type.ty == "text"
            && match part.content_type.subtype.as_str() {
                "plain" => self.text,
                "html" => self.html,
                _ => false,
            }
    }
}

impl Selection<'_> {
    fn taken(&self) -> Formats {
        Formats {
            text: self.outside.text || self.text.is_some(),
            html: self.outside.html || self.html.is_some(),
        }
    }
}

pub fn select_body(message: &ParsedMessage) -> DecodedBody {
    select_body_with(message, SelectOptions::default())
}

pub fn select_body_with(message: &ParsedMessage, options: SelectOptions) -> DecodedBody {
    let mut selection = Selection::default();
    let truncated = message.defects.iter().any(is_truncation);
    // The disposition of a root multipart describes the message itself. Hiding
    // the whole text of a mail behind it would show the user a blank one.
    let root = &message.root;
    walk(
        root,
        &mut selection,
        !root.is_multipart() && root.is_attachment(),
    );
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

/// Whether the sender attached this part instead of writing it as the message.
/// A name alone does not attach a multipart, since a sender can put a `name` on
/// the container that holds the message.
fn attached(part: &MimePart) -> bool {
    if part.is_multipart() {
        part.disposition == "attachment"
    } else {
        part.is_attachment()
    }
}

/// The files of a branch that supplies no body. An Outlook user expects a
/// document somebody attached to be there, wherever a broken sender put it, and
/// does not expect the images of a version of the message they never see.
fn keep_files<'a>(part: &'a MimePart, attached: bool, attachments: &mut Vec<&'a MimePart>) {
    let attached = attached || part.disposition == "attachment";
    if let PartBody::Multipart(children) = &part.body {
        for child in children {
            keep_files(child, attached, attachments);
        }
    } else if attached
        || (part.disposition.is_empty()
            && part.filename.is_some()
            && part.content_id.is_none()
            // A named text/calendar is one more version of the message.
            && part.content_type.essence() != "text/calendar")
    {
        attachments.push(part);
    }
}

fn walk<'a>(part: &'a MimePart, selection: &mut Selection<'a>, force_attachment: bool) {
    match &part.body {
        // A preview must never come from an attached document or a related
        // resource, even when it contains its own multipart/alternative.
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
            // Choose without regard to what stands before this alternative in a
            // multipart/mixed: that is other content, not a better version.
            // What an enclosing alternative chose does count, or its superseded
            // HTML would leave its images here.
            let mut chosen = Selection {
                outside: selection.outside,
                ..Selection::default()
            };
            for child in children.iter().rev() {
                let mut branch = Selection {
                    outside: chosen.taken(),
                    ..Selection::default()
                };
                walk(child, &mut branch, attached(child));
                if branch.text.is_none() && branch.html.is_none() {
                    keep_files(child, false, &mut chosen.attachments);
                    continue;
                }
                chosen.text = chosen.text.or(branch.text);
                chosen.html = chosen.html.or(branch.html);
                chosen.attachments.append(&mut branch.attachments);
            }
            // A gateway notice must stay visible even if it has only one
            // format. Filling its missing format from the original would
            // show different messages in plain text and HTML readers.
            if selection.text.is_some() || selection.html.is_some() {
                selection.attachments.extend(chosen.html.or(chosen.text));
            } else {
                selection.text = chosen.text;
                selection.html = chosen.html;
            }
            selection.attachments.append(&mut chosen.attachments);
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
                // A plain sibling can keep this branch alive even when a
                // later alternative replaced the related HTML. Its images
                // belong to the related root alone.
                if !attached(child) && selection.outside.supersedes(child) {
                    keep_files(part, false, &mut selection.attachments);
                    return;
                }
                walk(child, selection, attached(child));
            }
            for (index, child) in children.iter().enumerate() {
                if index != root {
                    walk(child, selection, true);
                }
            }
        }
        PartBody::Multipart(children) if part.content_type.subtype == "signed" => {
            if let Some((first, rest)) = children.split_first() {
                walk(first, selection, attached(first));
                for child in rest {
                    walk(child, selection, true);
                }
            }
        }
        PartBody::Multipart(children) => {
            for child in children {
                walk(child, selection, attached(child));
            }
        }
        PartBody::Leaf(_) if !force_attachment && part.content_type.ty == "text" => {
            if selection.outside.supersedes(part) {
                return;
            }
            match part.content_type.subtype.as_str() {
                "plain" if selection.text.is_none() => selection.text = Some(part),
                "html" if selection.html.is_none() => selection.html = Some(part),
                _ => selection.attachments.push(part),
            }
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
