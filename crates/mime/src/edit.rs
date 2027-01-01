//! Edits of a stored raw message that leave the rest of it alone.
//!
//! A user who changes the subject of a draft expects nothing else to change,
//! and a user who adds a file expects the text and the other files as they
//! were. So every edit here starts from the stored octets and copies what the
//! edit does not touch.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use bifrost_types::compose::{Address, AttachmentInline};
use bifrost_types::error::AccountError;
use bifrost_types::{DraftPatch, attachment_file_name};

use crate::address::parse_addr_spec;
use crate::body::BodySection;
use crate::entity::{
    OutboundEncoding, contains_delimiter, encode_payload, terminate_root, write_entity,
};
use crate::header::{HeaderMap, split_header_block};
use crate::limits::Defect;
use crate::params::parse_content_type;
use crate::parse::{MimePart, ParsedMessage, PartBody, multipart_segments, parse_message};
use crate::render::{
    Domain, RenderEntity, attachment_entity, body_entity, multipart_entity, stored_entity,
};
use crate::select::{
    AttachmentContent, DecodedAttachment, DecodedSections, listed_parts, read_sections,
    related_root, select_sections,
};
use crate::transfer::{TransferEncoding, decode_transfer};
use crate::writer::{HeaderValue, write_header, write_references};

/// Why a stored message could not be edited. Nothing was written.
#[derive(Debug)]
#[non_exhaustive]
pub enum EditError {
    /// The stored message cannot be read without a guess, and writing a guess
    /// back could destroy what it holds.
    Stored(&'static str),
    /// The writer refused something the caller supplied.
    Render(AccountError),
}

impl From<AccountError> for EditError {
    fn from(error: AccountError) -> Self {
        Self::Render(error)
    }
}

/// The top-level header fields the patch rewrites, by the caller's intent:
/// a clear names its field too, so the stored value cannot survive it.
/// `DraftPatch::identity` is not among them, since what it means for From is
/// the provider's to resolve first.
#[must_use]
pub fn patched_header_names(patch: &DraftPatch) -> Vec<&'static str> {
    [
        (patch.from.is_some(), "From"),
        (patch.reply_to.is_some(), "Reply-To"),
        (patch.to.is_some(), "To"),
        (patch.cc.is_some(), "Cc"),
        (patch.bcc.is_some(), "Bcc"),
        (patch.subject.is_some(), "Subject"),
        (patch.in_reply_to.is_some(), "In-Reply-To"),
        (patch.references.is_some(), "References"),
    ]
    .into_iter()
    .filter_map(|(set, name)| set.then_some(name))
    .collect()
}

/// Fields no saved edit keeps. The Date and the Message-ID are those of the
/// earlier version, and each revision is a message of its own (RFC 5322 section
/// 3.6.4). The others say how that version was delivered or vouch for its
/// octets. A server may add some on every save, and a chain of Received fields
/// that grows with each autosave ends in a relay refusing the mail as a loop
/// (RFC 5321 section 6.3). Resent fields go with the trace fields that separate
/// them.
const OUTDATED_BY_EDIT: [&str; 19] = [
    "Date",
    "Message-ID",
    "DKIM-Signature",
    "X-Google-DKIM-Signature",
    "Received",
    "X-Received",
    "Return-Path",
    "Delivered-To",
    "Authentication-Results",
    "ARC-Seal",
    "ARC-Message-Signature",
    "ARC-Authentication-Results",
    "Resent-Date",
    "Resent-From",
    "Resent-Sender",
    "Resent-To",
    "Resent-Cc",
    "Resent-Bcc",
    "Resent-Message-ID",
];

/// The field that asks for a read receipt (RFC 8098 section 2.1).
pub const RECEIPT_REQUEST: &str = "Disposition-Notification-To";

/// What a saved edit does to the top-level fields of a stored draft, beside
/// the new Date and Message-ID, which the provider or its adapter writes.
#[derive(Debug)]
#[non_exhaustive]
pub struct FieldEdit<'a> {
    /// The names of the stored fields that go. All others stay.
    pub dropped: Vec<&'static str>,
    /// Who gets the receipt now. The stored request is among the dropped
    /// fields then.
    pub receipt_to: Option<&'a Address>,
}

impl<'a> FieldEdit<'a> {
    /// The fields of an edit that writes something. `patch` has the sender
    /// resolved: its `identity` is not read.
    ///
    /// A changed or cleared From drops `Sender`, which names the agent of the
    /// author who is gone. An Outlook user expects the receipt where the mail is
    /// from, so a request that named the old author moves to the new one. Without
    /// a new author it goes, since a later save could not tell whom it named. One
    /// that somebody sent to another address stays, and so does one that, or whose
    /// author, cannot be read as a single mailbox.
    #[must_use]
    pub fn new(stored: &HeaderMap, patch: &'a DraftPatch) -> Self {
        let mut dropped = OUTDATED_BY_EDIT.to_vec();
        dropped.extend(patched_header_names(patch));
        let mut receipt_to = None;
        if let Some(author) = &patch.from {
            let old = sole_mailbox(stored, "From");
            let stays = matches!((&old, author), (Some(old), Some(new)) if same_mailbox(old, new));
            if !stays {
                dropped.push("Sender");
                if let (Some(old), Some(receipt)) = (&old, sole_mailbox(stored, RECEIPT_REQUEST))
                    && same_mailbox(old, &receipt)
                {
                    dropped.push(RECEIPT_REQUEST);
                    receipt_to = author.as_ref();
                }
            }
        }
        Self {
            dropped,
            receipt_to,
        }
    }

    #[must_use]
    pub fn drops(&self, name: &str) -> bool {
        self.dropped
            .iter()
            .any(|dropped| dropped.eq_ignore_ascii_case(name))
    }

    /// The moved receipt request as a header field without its CRLF.
    ///
    /// # Errors
    ///
    /// What [`write_header`] refuses.
    pub fn receipt_field(&self) -> Result<Option<String>, AccountError> {
        self.receipt_to
            .map(|to| {
                let to = HeaderValue::Addresses(std::slice::from_ref(to));
                write_header(RECEIPT_REQUEST, to)
            })
            .transpose()
    }
}

/// The mailbox of a header field that occurs once and names exactly one.
#[must_use]
pub fn sole_mailbox(headers: &HeaderMap, name: &str) -> Option<Address> {
    if headers.get_all(name).count() != 1 {
        return None;
    }
    let [only] = <[_; 1]>::try_from(headers.addresses_checked(name).ok()?).ok()?;
    Some(only)
}

fn same_mailbox(one: &Address, other: &Address) -> bool {
    match (
        parse_addr_spec(&one.address),
        parse_addr_spec(&other.address),
    ) {
        (Some(one), Some(other)) => one.same_mailbox(&other),
        _ => one.address == other.address,
    }
}

/// The fields the patch sets, each without its CRLF. A cleared or emptied
/// field writes nothing.
///
/// # Errors
///
/// What [`write_header`] and [`write_references`] refuse.
pub fn patched_header_fields(patch: &DraftPatch) -> Result<Vec<String>, AccountError> {
    let mut fields = Vec::new();
    if let Some(Some(from)) = &patch.from {
        fields.push(write_header(
            "From",
            HeaderValue::Addresses(std::slice::from_ref(from)),
        )?);
    }
    for (name, list) in [
        ("Reply-To", &patch.reply_to),
        ("To", &patch.to),
        ("Cc", &patch.cc),
        ("Bcc", &patch.bcc),
    ] {
        if let Some(list) = list
            && !list.is_empty()
        {
            fields.push(write_header(name, HeaderValue::Addresses(list))?);
        }
    }
    if let Some(Some(subject)) = &patch.subject {
        fields.push(write_header("Subject", HeaderValue::Unstructured(subject))?);
    }
    if let Some(Some(id)) = &patch.in_reply_to
        && let Some(id) = in_reply_to_id(id)
    {
        let id = format!("<{id}>");
        fields.push(write_header("In-Reply-To", HeaderValue::MessageIds(&id))?);
    }
    if let Some(references) = &patch.references
        && !references.is_empty()
    {
        // The writer applies the shared entry rule again and folds only
        // between ids.
        fields.push(write_references(references)?);
    }
    Ok(fields)
}

/// The id a `DraftPatch::in_reply_to` names, without the angle brackets a
/// caller may or may not have written. `None` when nothing remains of it.
#[must_use]
pub fn in_reply_to_id(id: &str) -> Option<&str> {
    let bare = id
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim();
    (!bare.is_empty()).then_some(bare)
}

/// Rebuild a stored message's top-level header block: every field named in
/// `drop` (case-insensitively, with all its continuation lines) is removed,
/// every other field is kept byte-for-byte in order, `add` is appended, and
/// the body after the first empty line is kept octet-for-octet. Header line
/// endings are written as CRLF; the body is not touched.
///
/// # Errors
///
/// A block that cannot be read unambiguously is refused rather than guessed
/// at: a continuation line before any field, a line that is neither a field
/// nor a continuation, or no header field at all.
pub fn splice_headers(raw: &[u8], drop: &[&str], add: &[String]) -> Result<Vec<u8>, &'static str> {
    // The boundary is the submission split: no separator means a header-only
    // draft, and a lone CR ending the input is not a separator (it is refused
    // below as a line that is not a field, rather than guessed at).
    let split = split_header_block(raw);
    let mut out = Vec::with_capacity(raw.len() + add.iter().map(String::len).sum::<usize>());
    for field in top_level_fields(split.header)? {
        if !drop
            .iter()
            .any(|name| name.eq_ignore_ascii_case(field.name))
        {
            field.write(&mut out);
        }
    }
    for field in add {
        out.extend_from_slice(field.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(split.body);
    Ok(out)
}

/// A header field as stored: its lines without their line breaks.
struct Field<'a> {
    name: &'a str,
    lines: Vec<&'a [u8]>,
}

impl Field<'_> {
    fn write(&self, out: &mut Vec<u8>) {
        for line in &self.lines {
            out.extend_from_slice(line);
            out.extend_from_slice(b"\r\n");
        }
    }

    fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    /// Whether the field describes the body and not the message (RFC 2045
    /// section 9).
    fn is_entity(&self) -> bool {
        self.name
            .get(..8)
            .is_some_and(|start| start.eq_ignore_ascii_case("content-"))
    }
}

fn top_level_fields(header: &[u8]) -> Result<Vec<Field<'_>>, &'static str> {
    let fields = fields(header)?;
    if fields.is_empty() {
        return Err("the stored draft has no header fields");
    }
    Ok(fields)
}

fn fields(header: &[u8]) -> Result<Vec<Field<'_>>, &'static str> {
    const NOT_A_FIELD: &str =
        "the stored draft's header block holds a line that is not a header field";
    let mut fields: Vec<Field<'_>> = Vec::new();
    for line in header.split_inclusive(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if matches!(line.first(), Some(b' ' | b'\t')) {
            fields
                .last_mut()
                .ok_or("the stored draft's header block starts with a continuation line")?
                .lines
                .push(line);
        } else {
            fields.push(Field {
                name: field_name(line).ok_or(NOT_A_FIELD)?,
                lines: vec![line],
            });
        }
    }
    Ok(fields)
}

/// The field name of a header line: printable ASCII other than `:` before
/// the colon, allowing the obsolete whitespace before it.
fn field_name(line: &[u8]) -> Option<&str> {
    let colon = line.iter().position(|&byte| byte == b':')?;
    let name = line[..colon].trim_ascii_end();
    if name.is_empty() || !name.iter().all(|byte| (33..=126).contains(byte)) {
        return None;
    }
    std::str::from_utf8(name).ok()
}

/// The sections of a stored message, for an edit that changes some of them.
///
/// # Errors
///
/// [`EditError::Stored`] if the text cannot be read without a guess. Damage to
/// the files does not count, since [`replace_body`] copies them.
pub fn stored_sections(raw: &[u8]) -> Result<Vec<BodySection>, EditError> {
    readable_sections(&parse_message(raw))
}

fn readable_sections(message: &ParsedMessage) -> Result<Vec<BodySection>, EditError> {
    let (sections, defects) = read_sections(message);
    if defects.is_empty() {
        Ok(sections)
    } else {
        Err(EditError::Stored(
            "text of the stored draft is damaged, and writing it again could lose some of it",
        ))
    }
}

/// The stored message with another body, and with `files` in place of the files
/// that [`select_sections`] lists. Without `files`, those stay.
///
/// Every top-level field that describes the message and not its body is kept as
/// stored. A stored file that stays, or that equals one of `files`, is copied
/// with its own header fields and its octets, damaged or not. It only gets a
/// Content-Disposition if it would otherwise read as text of the message in its
/// new place.
///
/// # Errors
///
/// An ambiguous header block, as in [`splice_headers`], stored files that
/// cannot be copied, or a new file the renderer refuses.
pub fn replace_body(
    raw: &[u8],
    body: &[BodySection],
    files: Option<&[AttachmentInline]>,
) -> Result<Vec<u8>, EditError> {
    let message = parse_message(raw);
    let before = select_sections(&message);
    let framed = !before.defects.iter().any(is_framing);
    let (fates, new) = match files {
        Some(files) if framed => plan(
            &message,
            &listed_parts(&message),
            &before.attachments,
            files,
        ),
        Some(files) => (Vec::new(), (0..files.len()).collect()),
        None if framed => {
            let all = 0..before.attachments.len();
            (all.map(Fate::Kept).collect(), Vec::new())
        }
        None => {
            return Err(EditError::Stored(
                "the stored draft is damaged, and its files cannot be told apart",
            ));
        }
    };
    rebuild(
        raw,
        &message,
        &before,
        body,
        &fates,
        files.unwrap_or_default(),
        new,
    )
}

/// The message with `body`, then the files that are kept or new.
fn rebuild(
    raw: &[u8],
    message: &ParsedMessage,
    before: &DecodedSections,
    body: &[BodySection],
    fates: &[Fate],
    files: &[AttachmentInline],
    mut new: Vec<usize>,
) -> Result<Vec<u8>, EditError> {
    let listed = listed_parts(message);
    let mut kept = Vec::new();
    for ((part, old), fate) in listed.iter().zip(&before.attachments).zip(fates) {
        match fate {
            Fate::Kept(index) => kept.push((*index, std::ptr::from_ref(*part), old)),
            Fate::Replaced(index) => new.push(*index),
            Fate::Cut => {}
        }
    }
    let wanted = kept.iter().map(|(_, part, old)| (*part, *old)).collect();
    let mut copies = Vec::with_capacity(kept.len());
    copy_files(raw, &message.root, true, &wanted, &mut copies)?;
    // The old places are gone, so the files take the order of the request.
    let mut children: Vec<(usize, RenderEntity, Option<&DecodedAttachment>)> = kept
        .into_iter()
        .zip(copies)
        .map(|((index, _, old), copy)| (index, copy, Some(old)))
        .collect();
    for index in new {
        children.push((index, attachment_entity(&files[index])?, None));
    }
    children.sort_by_key(|(index, ..)| *index);
    let (children, expected): (Vec<_>, Vec<_>) = children
        .into_iter()
        .map(|(_, entity, old)| (entity, old))
        .unzip();
    let edited = with_entity(raw, &body_entity(body, children))?;
    let after = select_sections(&parse_message(&edited));
    let same = expected.iter().enumerate().all(|(index, old)| {
        old.is_none_or(|old| {
            after.attachments.get(index).is_some_and(|now| {
                let named = old.filename.is_none() || now.filename == old.filename;
                named && is_same_file(now, old) && now.content == old.content
            })
        })
    });
    if same && !after.defects.iter().any(is_framing) {
        Ok(edited)
    } else {
        Err(EditError::Stored(
            "a file of the stored draft cannot be kept beside another body",
        ))
    }
}

/// The wanted parts in message order, as they are stored. `raw` is the entity
/// that the parser read as `part`.
fn copy_files(
    raw: &[u8],
    part: &MimePart,
    root: bool,
    wanted: &HashMap<PartId, &DecodedAttachment>,
    copies: &mut Vec<RenderEntity>,
) -> Result<(), EditError> {
    const DAMAGED: EditError =
        EditError::Stored("a container of files in the stored draft is damaged");
    let split = split_header_block(raw);
    // Below a multipart, the last line break belongs to the next delimiter.
    let body = if root {
        split.body
    } else {
        split
            .body
            .strip_suffix(b"\r\n")
            .or_else(|| split.body.strip_suffix(b"\n"))
            .unwrap_or(split.body)
    };
    if let Some(old) = wanted.get(&std::ptr::from_ref(part)) {
        copies.push(copy_file(split.header, body, part, root, old)?);
        return Ok(());
    }
    let PartBody::Multipart(children) = &part.body else {
        return Ok(());
    };
    if !touches(part, wanted) {
        return Ok(());
    }
    let mut defects = Vec::new();
    // No sender may encode a multipart, but the parser reads one that is.
    let content = if part.encoding.is_identity() {
        Cow::Borrowed(split.body)
    } else {
        let ended = body.len() < split.body.len();
        decode_transfer(part.encoding, body, ended, &mut defects)
    };
    let segments = multipart_segments(&content, &part.content_type);
    if !defects.is_empty() || segments.len() != children.len() {
        return Err(DAMAGED);
    }
    for (segment, child) in segments.iter().zip(children) {
        copy_files(segment, child, false, wanted, copies)?;
    }
    Ok(())
}

fn copy_file(
    header: &[u8],
    body: &[u8],
    part: &MimePart,
    root: bool,
    old: &DecodedAttachment,
) -> Result<RenderEntity, EditError> {
    // A name or an attachment disposition makes a file of a text. Without
    // either, it was one for the place it had.
    let nameless_text = old.filename.is_none()
        && part.disposition != "attachment"
        && matches!(old.content_type.as_str(), "text/plain" | "text/html");
    let mut lines = Vec::new();
    for field in fields(header).map_err(EditError::Stored)? {
        // The other fields of a root are those of the message.
        if (!root || field.is_entity()) && !(nameless_text && field.is("Content-Disposition")) {
            field.write(&mut lines);
        }
    }
    if part.headers.get("Content-Type").is_none() {
        // The type a multipart/digest gave it.
        lines.extend_from_slice(format!("Content-Type: {}\r\n", old.content_type).as_bytes());
    }
    if nameless_text || part.disposition.is_empty() {
        lines.extend_from_slice(match (old.inline, nameless_text) {
            // Still not listed as an attachment by clients that hide these.
            (true, true) => b"Content-Disposition: inline; filename=resource\r\n".as_slice(),
            (true, false) => b"Content-Disposition: inline\r\n",
            (false, _) => b"Content-Disposition: attachment\r\n",
        });
    }
    Ok(stored_entity(lines, body.to_vec(), domain_of(part, body)))
}

fn domain_of(part: &MimePart, body: &[u8]) -> Domain {
    if declares_binary(part) {
        Domain::Binary
    } else if body.is_ascii() {
        Domain::SevenBit
    } else {
        Domain::EightBit
    }
}

fn with_entity(raw: &[u8], entity: &RenderEntity) -> Result<Vec<u8>, EditError> {
    let header = split_header_block(raw).header;
    let mut out = Vec::new();
    for field in top_level_fields(header).map_err(EditError::Stored)? {
        if !field.is_entity() && !field.is("MIME-Version") {
            field.write(&mut out);
        }
    }
    out.extend_from_slice(b"MIME-Version: 1.0\r\n");
    write_entity(entity, &mut out);
    terminate_root(&mut out);
    Ok(out)
}

/// The stored message with `files` in place of the files that
/// [`select_sections`] lists.
///
/// A file that is in both stays as it is, with its own header fields and in its
/// place. Another image under the Content-ID of a resource of a
/// `multipart/related` goes where the old one was, so that a reader still finds
/// it there. The rest of the old files are cut out, and the new ones follow the
/// stored content. Nothing else changes, down to the boundaries. What the
/// selector does not list stays, such as the images of an HTML version that a
/// later one replaced.
///
/// The result is read back and compared. Where the stored structure cannot be
/// edited like that, such as a signed entity that loses a file, the message is
/// written again as by [`replace_body`], with the sections it has. A user who attaches a file
/// expects a saved draft, and not a refusal to protect a signature that the
/// edit breaks anyway.
///
/// # Errors
///
/// [`EditError::Stored`] if the framing of the stored message is damaged, or if
/// it would have to be written again and some of its text is damaged.
pub fn replace_files(raw: &[u8], files: &[AttachmentInline]) -> Result<Vec<u8>, EditError> {
    let message = parse_message(raw);
    let before = select_sections(&message);
    if before.defects.iter().any(is_framing) {
        return Err(EditError::Stored(
            "the structure of the stored draft is damaged",
        ));
    }
    let (fates, new) = plan(
        &message,
        &listed_parts(&message),
        &before.attachments,
        files,
    );
    if let Some(edited) = edit_in_place(raw, &message, &before, &fates, files, &new)? {
        return Ok(edited);
    }
    let sections = readable_sections(&message)?;
    rebuild(raw, &message, &before, &sections, &fates, files, new)
}

/// Whether the defect makes it uncertain where a part starts and ends, or how
/// its header reads. Damage inside the content of a part is no obstacle to
/// copying it.
fn is_framing(defect: &Defect) -> bool {
    !matches!(
        defect,
        Defect::MalformedBase64
            | Defect::MalformedQuotedPrintable
            | Defect::UnknownTransferEncoding
            | Defect::UnknownCharset
            | Defect::UndecodableText
    )
}

type PartId = *const MimePart;

/// What becomes of a listed file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// The index of the requested file that equals it.
    Kept(usize),
    Cut,
    /// The index of the requested file that takes its place.
    Replaced(usize),
}

/// What becomes of every listed file, and the requested ones that are new.
fn plan(
    message: &ParsedMessage,
    listed: &[&MimePart],
    stored: &[DecodedAttachment],
    files: &[AttachmentInline],
) -> (Vec<Fate>, Vec<usize>) {
    let mut open: Vec<usize> = (0..files.len()).collect();
    let mut fates: Vec<Fate> = stored
        .iter()
        .zip(listed)
        .map(|(old, part)| {
            let same = |index: &usize| {
                let file = &files[*index];
                alike(old, part, file) && holds(old, file)
            };
            match open.iter().position(same) {
                Some(found) => Fate::Kept(open.remove(found)),
                None => Fate::Cut,
            }
        })
        .collect();
    let mut slots = HashSet::new();
    resource_slots(&message.root, true, &mut slots);
    for ((fate, part), old) in fates.iter_mut().zip(listed).zip(stored) {
        if *fate != Fate::Cut || !old.inline || !slots.contains(&std::ptr::from_ref(*part)) {
            continue;
        }
        let same_id = |id: &Option<String>| id.is_some() && *id == old.content_id;
        if stored.iter().filter(|old| same_id(&old.content_id)).count() != 1
            || files.iter().filter(|new| same_id(&new.content_id)).count() != 1
        {
            continue;
        }
        if let Some(found) = open.iter().position(|index| {
            same_id(&files[*index].content_id) && alike(old, part, &files[*index])
        }) {
            *fate = Fate::Replaced(open.remove(found));
        }
    }
    (fates, open)
}

/// Equal in everything but the bytes. Hydration gives the type without its
/// parameters, so a request without any asks for no change. One that states
/// another charset does. The stored name is as a reader sees it, so the requested
/// one is read the same way: a client that saves its own `a/b.png` again and again
/// means the file it saved first, and the picture keeps its place.
fn alike(old: &DecodedAttachment, part: &MimePart, new: &AttachmentInline) -> bool {
    let stored = part.declared_content_type();
    let wanted = parse_content_type(&new.mime);
    let same_parameters = wanted.params.iter().all(|(name, value)| {
        stored
            .param(name)
            .is_some_and(|stored| match name.as_str() {
                "charset" => stored.eq_ignore_ascii_case(value),
                _ => stored == value,
            })
    });
    same_parameters
        && old.filename == attachment_file_name(&new.filename)
        && old.content_id == new.content_id
        && old.inline == new.inline
        && old.content_type == wanted.essence()
}

fn holds(old: &DecodedAttachment, new: &AttachmentInline) -> bool {
    matches!(&old.content, AttachmentContent::Bytes(bytes) if *bytes == new.data)
}

/// The leaves that the root of a `multipart/related` can show, where a new
/// picture is found as the old one was. Not below an attached multipart, where
/// a reader offers it for download.
fn resource_slots(part: &MimePart, root: bool, slots: &mut HashSet<PartId>) {
    let PartBody::Multipart(children) = &part.body else {
        return;
    };
    if !root && part.disposition == "attachment" {
        return;
    }
    let main = (part.content_type.subtype == "related").then(|| related_root(part, children));
    for (index, child) in children.iter().enumerate() {
        if main.is_some_and(|main| main != index)
            && matches!(child.body, PartBody::Leaf(_))
            && !matches!(child.content_type.ty.as_str(), "multipart" | "message")
        {
            slots.insert(std::ptr::from_ref(child));
        }
        resource_slots(child, false, slots);
    }
}

/// `None` if the structure does not allow it, or if the result does not read
/// back as it should.
fn edit_in_place(
    raw: &[u8],
    message: &ParsedMessage,
    before: &DecodedSections,
    fates: &[Fate],
    files: &[AttachmentInline],
    new: &[usize],
) -> Result<Option<Vec<u8>>, EditError> {
    let listed = listed_parts(message);
    let mut changes: HashMap<PartId, Option<&AttachmentInline>> = HashMap::new();
    for (part, fate) in listed.iter().zip(fates) {
        match fate {
            Fate::Kept(_) => {}
            Fate::Cut => {
                changes.insert(std::ptr::from_ref(*part), None);
            }
            Fate::Replaced(index) => {
                changes.insert(std::ptr::from_ref(*part), Some(&files[*index]));
            }
        }
    }
    let edited = match rewrite(raw, &message.root, &changes)? {
        Some(Rewritten::Same) => raw.to_vec(),
        Some(Rewritten::New(edited)) => edited,
        // A message without any content left has no place for the new files.
        Some(Rewritten::Gone) | None => return Ok(None),
    };
    let entities = new
        .iter()
        .map(|index| attachment_entity(&files[*index]))
        .collect::<Result<Vec<_>, _>>()?;
    let edited = if entities.is_empty() {
        edited
    } else if let Some(appended) = append(&edited, &message.root, &entities) {
        appended
    } else {
        wrap(&edited, &message.root, entities)?
    };
    let proven = reads_back(&edited, before, fates, files, new);
    Ok(proven.then_some(edited))
}

enum Rewritten {
    Same,
    /// The whole entity, or nothing of it, is left.
    New(Vec<u8>),
    Gone,
}

/// Whether `part` or something in it is among `parts`.
fn touches<T>(part: &MimePart, parts: &HashMap<PartId, T>) -> bool {
    parts.contains_key(&std::ptr::from_ref(part))
        || matches!(&part.body, PartBody::Multipart(children)
            if children.iter().any(|child| touches(child, parts)))
}

/// `raw` is the entity that the parser read as `part`, with the line break that
/// belongs to the delimiter after it. `None` if the entity cannot be edited in
/// place.
fn rewrite(
    raw: &[u8],
    part: &MimePart,
    changes: &HashMap<PartId, Option<&AttachmentInline>>,
) -> Result<Option<Rewritten>, EditError> {
    match changes.get(&std::ptr::from_ref(part)) {
        Some(None) => return Ok(Some(Rewritten::Gone)),
        Some(Some(file)) => return Ok(replace_payload(raw, file)?.map(Rewritten::New)),
        None => {}
    }
    let PartBody::Multipart(children) = &part.body else {
        return Ok(Some(Rewritten::Same));
    };
    if !touches(part, changes) {
        return Ok(Some(Rewritten::Same));
    }
    // A signature covers what it signs, and a transfer encoded multipart has no
    // delimiter lines to cut at.
    if part.content_type.subtype == "signed" || !part.encoding.is_identity() {
        return Ok(None);
    }
    let body = split_header_block(raw).body;
    let segments = multipart_segments(body, &part.content_type);
    if segments.len() != children.len() {
        return Ok(None);
    }
    let mut out = raw[..raw.len() - body.len()].to_vec();
    // The end of the last segment that was kept.
    let mut end = None;
    for (segment, child) in segments.iter().zip(children) {
        let content = match rewrite(segment, child, changes)? {
            Some(Rewritten::Same) => None,
            Some(Rewritten::New(content)) => Some(content),
            Some(Rewritten::Gone) => continue,
            None => return Ok(None),
        };
        let start = offset(body, segment);
        // The preamble and the first delimiter, or the delimiter line before
        // this segment.
        let lead = match end {
            None => &body[..offset(body, segments[0])],
            Some(_) => delimiter_before(body, start),
        };
        out.extend_from_slice(lead);
        out.extend_from_slice(content.as_deref().unwrap_or(segment));
        end = Some(start + segment.len());
    }
    let Some(last) = segments.last().filter(|_| end.is_some()) else {
        return Ok(Some(Rewritten::Gone));
    };
    out.extend_from_slice(&body[offset(body, last) + last.len()..]);
    Ok(Some(Rewritten::New(out)))
}

/// Where `part`, a slice of `whole`, starts in it.
fn offset(whole: &[u8], part: &[u8]) -> usize {
    part.as_ptr().addr() - whole.as_ptr().addr()
}

/// The line that ends at `start`, its line break included.
fn delimiter_before(body: &[u8], start: usize) -> &[u8] {
    let line = &body[..start];
    let text = line.strip_suffix(b"\n").unwrap_or(line);
    let begin = text
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    &line[begin..]
}

/// The same part with other bytes. Its own fields stay, such as the
/// Content-Location that the HTML can name it by, except those that describe the
/// old bytes. A Content-Disposition can, with the size and the dates of a file.
fn replace_payload(raw: &[u8], file: &AttachmentInline) -> Result<Option<Vec<u8>>, AccountError> {
    let Ok(stored) = fields(split_header_block(raw).header) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for field in &stored {
        if ![
            "Content-Transfer-Encoding",
            "Content-MD5",
            "Content-Disposition",
        ]
        .iter()
        .any(|name| field.is(name))
        {
            field.write(&mut out);
        }
    }
    let name = [("filename", file.filename.as_str())];
    let disposition = write_header(
        "Content-Disposition",
        HeaderValue::Parameterized {
            value: "inline",
            parameters: if file.filename.is_empty() { &[] } else { &name },
        },
    )?;
    out.extend_from_slice(disposition.as_bytes());
    out.extend_from_slice(b"\r\nContent-Transfer-Encoding: base64\r\n\r\n");
    out.extend_from_slice(&encode_payload(&file.data, OutboundEncoding::Base64));
    out.extend_from_slice(b"\r\n");
    Ok(Some(out))
}

/// The new files as the last parts of a message that is a `multipart/mixed`
/// already. `None` if it is not, if a part with UTF-8 in its header would need
/// another label on the root, or if a file holds the delimiter.
fn append(raw: &[u8], root: &MimePart, entities: &[RenderEntity]) -> Option<Vec<u8>> {
    if !root.is_multipart()
        || root.content_type.subtype != "mixed"
        || !root.encoding.is_identity()
        || entities
            .iter()
            .any(|entity| entity.domain() != Domain::SevenBit)
    {
        return None;
    }
    let body = split_header_block(raw).body;
    let segments = multipart_segments(body, &root.content_type);
    let delimiter = delimiter_before(body, offset(body, segments.first()?));
    // A file can hold this line, such as a saved copy of the same message.
    let boundary = std::str::from_utf8(delimiter.trim_ascii_end())
        .ok()?
        .strip_prefix("--")?;
    if entities
        .iter()
        .any(|entity| contains_delimiter(entity, boundary))
    {
        return None;
    }
    let last = segments.last()?;
    let end = raw.len() - body.len() + offset(body, last) + last.len();
    let mut out = raw[..end].to_vec();
    for entity in entities {
        out.extend_from_slice(delimiter);
        write_entity(entity, &mut out);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(&raw[end..]);
    Some(out)
}

/// The stored content as the first part of a new `multipart/mixed`.
fn wrap(raw: &[u8], root: &MimePart, entities: Vec<RenderEntity>) -> Result<Vec<u8>, EditError> {
    let split = split_header_block(raw);
    let mut header = Vec::new();
    for field in fields(split.header).map_err(EditError::Stored)? {
        // On the root, this describes the message, and no reader hides it
        // behind that. On a part, it would make a file of the whole text.
        let describes_message = root.is_multipart() && field.is("Content-Disposition");
        if field.is_entity() && !describes_message {
            field.write(&mut header);
        }
    }
    let domain = domain_of(root, split.body);
    let mut children = vec![stored_entity(header, split.body.to_vec(), domain)];
    children.extend(entities);
    with_entity(raw, &multipart_entity("mixed", children))
}

fn declares_binary(part: &MimePart) -> bool {
    part.encoding == TransferEncoding::Binary
        || match &part.body {
            PartBody::Multipart(children) => children.iter().any(declares_binary),
            PartBody::Embedded { message, .. } => declares_binary(&message.root),
            _ => false,
        }
}

/// Whether the edited message reads as the edit intends: the same text, the
/// kept files as they were, and the new ones after them. This also finds a part
/// that a parser limit cuts off.
fn reads_back(
    edited: &[u8],
    before: &DecodedSections,
    fates: &[Fate],
    files: &[AttachmentInline],
    new: &[usize],
) -> bool {
    let after = select_sections(&parse_message(edited));
    if after.defects.iter().any(is_framing) || after.sections != before.sections {
        return false;
    }
    let mut found = after.attachments.iter();
    for (old, fate) in before.attachments.iter().zip(fates) {
        let content_matches = |now: &DecodedAttachment| match fate {
            Fate::Replaced(index) => holds(now, &files[*index]),
            _ => now.content == old.content,
        };
        if *fate != Fate::Cut
            && !found.next().is_some_and(|now| {
                now.filename == old.filename && is_same_file(now, old) && content_matches(now)
            })
        {
            return false;
        }
    }
    // The renderer normalizes the name and the type of a new file.
    new.iter().all(|index| {
        let file = &files[*index];
        found.next().is_some_and(|now| {
            holds(now, file) && now.content_id == file.content_id && now.inline == file.inline
        })
    }) && found.next().is_none()
}

/// Apart from the name and the bytes.
fn is_same_file(now: &DecodedAttachment, old: &DecodedAttachment) -> bool {
    now.content_type == old.content_type
        && now.content_id == old.content_id
        && now.inline == old.inline
}

#[cfg(test)]
#[path = "edit_tests.rs"]
mod tests;
