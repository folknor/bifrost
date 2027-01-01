use std::borrow::Cow;

use bifrost_types::attachment_file_name;
use bytes::Bytes;

use super::charset::decode_charset;
use super::header::{HeaderMap, split_headers};
use super::limits::{Defect, MimeLimits};
use super::params::{ContentType, parse_content_type, parse_disposition};
use super::transfer::{TransferEncoding, decode_transfer};
use super::wire::{Delimiters, split_segments};

/// Transfer-decoded contents of a MIME entity.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum PartBody {
    Leaf(Vec<u8>),
    Multipart(Vec<MimePart>),
    Embedded {
        raw: Bytes,
        message: Box<ParsedMessage>,
    },
    /// A part whose bytes are somewhere else, in a tree built from a provider's
    /// parsed parts. The parser never makes one. Selection treats it as the
    /// leaf it stands for, so where a provider keeps a part changes nothing.
    /// [`crate::missing_body_mut`] finds the ones to load as text.
    External {
        /// The provider's name for the bytes.
        id: String,
        size: Option<u64>,
    },
    /// A part whose bytes cannot be had, in the same kind of tree. It keeps the
    /// place of the part. Selection prefers an older version of the text over one
    /// that lacks this part, marks the message incomplete, and lists no file for
    /// it, since a user would take an empty one for what the sender attached.
    Unavailable,
}

/// Result of transfer decoding alone, independent of MIME framing and limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransferOutcome {
    /// No detected transfer damage. Includes a valid empty payload.
    Whole,
    /// The decoder recovered bytes from malformed or ambiguous input.
    Recovered,
    /// Malformed or ambiguous input yielded no bytes.
    Lost,
    /// The raw payload is available without transfer decoding.
    Unsupported,
}

#[derive(Debug, Clone)]
pub struct MimePart {
    /// Only this entity's defects, excluding descendants.
    pub defects: Vec<Defect>,
    /// Bytes after transfer decoding and before parsing nested entities.
    /// None for synthetic trees built from a provider's parsed parts.
    pub decoded_len: Option<usize>,
    /// Original type when an unknown encoding forces octet-stream.
    pub original_content_type: Option<ContentType>,
    pub headers: HeaderMap,
    pub content_type: ContentType,
    pub encoding: TransferEncoding,
    pub disposition: String,
    pub filename: Option<String>,
    pub content_id: Option<String>,
    pub description: Option<String>,
    pub body: PartBody,
}

impl MimePart {
    /// Includes the implicit message/rfc822 type inside multipart/digest.
    pub fn declared_content_type(&self) -> &ContentType {
        self.original_content_type
            .as_ref()
            .unwrap_or(&self.content_type)
    }

    pub fn has_header_separator(&self) -> bool {
        !self.defects.contains(&Defect::MissingHeaderSeparator)
    }

    /// None for leaves, including containers the parser did not expand.
    pub fn multipart_closed(&self) -> Option<bool> {
        self.is_multipart()
            .then(|| !self.defects.contains(&Defect::UnclosedMultipart))
    }

    /// Check header and framing defects separately before saving a file.
    pub fn transfer_outcome(&self) -> TransferOutcome {
        if self.encoding == TransferEncoding::Unknown {
            return TransferOutcome::Unsupported;
        }
        if !self.defects.iter().any(|defect| {
            matches!(
                defect,
                Defect::MalformedBase64
                    | Defect::MalformedQuotedPrintable
                    | Defect::ConflictingTransferEncoding
                    | Defect::FoldedTransferEncoding
            )
        }) {
            return TransferOutcome::Whole;
        }
        if self.decoded_len == Some(0) {
            TransferOutcome::Lost
        } else {
            TransferOutcome::Recovered
        }
    }

    fn collect_defects(&self, out: &mut Vec<Defect>) {
        out.extend_from_slice(&self.defects);
        match &self.body {
            PartBody::Multipart(children) => {
                for child in children {
                    child.collect_defects(out);
                }
            }
            PartBody::Embedded { message, .. } => out.extend_from_slice(&message.defects),
            PartBody::Leaf(_) | PartBody::External { .. } | PartBody::Unavailable => {}
        }
    }

    fn into_message(self) -> ParsedMessage {
        let mut defects = Vec::new();
        self.collect_defects(&mut defects);
        ParsedMessage {
            headers: self.headers.clone(),
            root: self,
            defects,
        }
    }

    pub fn text(&self) -> Option<String> {
        self.text_with(&MimeLimits::default(), &mut Vec::new())
    }

    pub fn text_with(&self, limits: &MimeLimits, defects: &mut Vec<Defect>) -> Option<String> {
        let PartBody::Leaf(bytes) = &self.body else {
            return None;
        };
        let text = decode_charset(
            self.content_type.charset().unwrap_or("us-ascii"),
            bytes,
            defects,
        );
        if text.len() <= limits.max_text_bytes {
            return Some(text);
        }
        defects.push(Defect::TextTruncated);
        let mut end = limits.max_text_bytes.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Some(text[..end].to_owned())
    }

    pub fn bytes(&self) -> Option<&[u8]> {
        match &self.body {
            PartBody::Leaf(bytes) => Some(bytes),
            _ => None,
        }
    }
    pub fn is_multipart(&self) -> bool {
        matches!(self.body, PartBody::Multipart(_))
    }
    pub fn is_attachment(&self) -> bool {
        self.disposition == "attachment"
            || self.filename.is_some()
            || (self.content_type.ty != "text" && self.content_type.ty != "multipart")
    }
}

#[derive(Debug, Clone)]
pub struct ParsedMessage {
    pub headers: HeaderMap,
    pub root: MimePart,
    pub defects: Vec<Defect>,
}

pub fn parse_message(raw: &[u8]) -> ParsedMessage {
    parse_message_with_limits(raw, MimeLimits::default())
}

pub fn parse_message_with_limits(raw: &[u8], limits: MimeLimits) -> ParsedMessage {
    let mut root = parse_entity(
        &raw[..raw.len().min(limits.max_input_bytes)],
        ContentType::text_plain_us_ascii(),
        0,
        &mut 0,
        &limits,
        None,
        false,
    );
    if raw.len() > limits.max_input_bytes {
        root.defects.insert(0, Defect::Truncated);
    }
    root.into_message()
}

fn parse_entity(
    raw: &[u8],
    default_type: ContentType,
    depth: usize,
    count: &mut usize,
    limits: &MimeLimits,
    backing: Option<&Bytes>,
    framed: bool,
) -> MimePart {
    *count += 1;
    let mut defects = Vec::new();
    let (headers, body) = split_headers(raw, limits, &mut defects);
    // Let the header scanner see the blank line of a legal empty part.
    // For nonempty parts the delimiter owns one final line break. Keep
    // the same trimming for the final child of an unclosed multipart.
    let content = if framed {
        body.strip_suffix(b"\r\n")
            .or_else(|| body.strip_suffix(b"\n"))
            .unwrap_or(body)
    } else {
        body
    };
    let ended = content.len() < body.len();
    let mut content_type = headers
        .get("Content-Type")
        .map(parse_content_type)
        .unwrap_or(default_type);
    let encoding = {
        let mut labels = headers.get_all("Content-Transfer-Encoding").map(str::trim);
        let first = labels.next().unwrap_or("7bit");
        let encoding = TransferEncoding::from_token(first);
        // Labels such as 7bit and 8bit differ and leave the bytes alike.
        if labels.any(|label| {
            !label.eq_ignore_ascii_case(first)
                && !(encoding.is_identity() && TransferEncoding::from_token(label).is_identity())
        }) {
            defects.push(Defect::ConflictingTransferEncoding);
        }
        encoding
    };
    let (disposition, disposition_params) = headers
        .get("Content-Disposition")
        .map(parse_disposition)
        .unwrap_or_default();
    let filename = disposition_params
        .iter()
        .find(|(key, _)| key == "filename")
        // Both parameter readers already RFC 2047-decode a plain value; a
        // second pass here would decode an RFC 2231 value whose literal text
        // merely looks like an encoded word.
        .and_then(|(_, value)| attachment_file_name(value))
        .or_else(|| content_type.param("name").and_then(attachment_file_name));
    let content_id = headers
        .get("Content-ID")
        .map(|value| value.trim().trim_matches(['<', '>']).to_owned())
        .filter(|value| !value.is_empty());
    let description = headers.get_decoded("Content-Description");
    let decoded = decode_transfer(encoding, content, ended, &mut defects);
    let decoded_len = Some(decoded.len());
    // Only identity decodings still refer to an enclosing embedded message.
    let backing = backing.filter(|_| matches!(decoded, Cow::Borrowed(_)));
    let original_content_type = (encoding == TransferEncoding::Unknown).then(|| {
        std::mem::replace(
            &mut content_type,
            ContentType {
                ty: "application".into(),
                subtype: "octet-stream".into(),
                params: Vec::new(),
            },
        )
    });
    let is_multipart = content_type.ty == "multipart";
    let body = if is_multipart {
        let spellings = content_type.boundary_spellings();
        if !spellings.is_empty() {
            if depth >= limits.max_depth {
                defects.push(Defect::DepthExceeded);
                PartBody::Leaf(decoded.into_owned())
            } else if *count >= limits.max_parts {
                defects.push(Defect::PartCountExceeded);
                PartBody::Leaf(decoded.into_owned())
            } else {
                let (segments, closed) =
                    split_multipart(&decoded, &spellings, limits.max_parts - *count);
                if !closed {
                    defects.push(Defect::UnclosedMultipart);
                }
                // No line is a delimiter of this boundary. The parts may be
                // there under another one, so the bytes stay as they are, for
                // the user to open as a file.
                let unopened = !closed && segments.is_empty() && !decoded.trim_ascii().is_empty();
                let child_default = if content_type.subtype == "digest" {
                    ContentType::message_rfc822()
                } else {
                    ContentType::text_plain_us_ascii()
                };
                let mut children = Vec::new();
                for segment in segments {
                    if *count >= limits.max_parts {
                        defects.push(Defect::PartCountExceeded);
                        break;
                    }
                    children.push(parse_entity(
                        segment,
                        child_default.clone(),
                        depth + 1,
                        count,
                        limits,
                        backing,
                        true,
                    ));
                }
                if unopened {
                    PartBody::Leaf(decoded.into_owned())
                } else {
                    PartBody::Multipart(children)
                }
            }
        } else {
            defects.push(Defect::MissingBoundary);
            PartBody::Leaf(decoded.into_owned())
        }
    } else if !limits.opaque_rfc822
        && content_type.ty == "message"
        && content_type.subtype == "rfc822"
    {
        // The embedded message shares the ENCLOSING depth and part budget. A
        // fresh budget per nesting level (which a plain `parse_message` call
        // here would give it) means a chain of `message/rfc822` wrappers
        // recurses as deep as the input is long, which is a stack overflow on
        // hostile mail rather than a bounded parse.
        if depth >= limits.max_depth {
            defects.push(Defect::DepthExceeded);
            PartBody::Leaf(decoded.into_owned())
        } else if *count >= limits.max_parts {
            defects.push(Defect::PartCountExceeded);
            PartBody::Leaf(decoded.into_owned())
        } else {
            let raw = match (backing, decoded) {
                (Some(parent), Cow::Borrowed(slice)) => parent.slice_ref(slice),
                (_, data) => Bytes::from(data.into_owned()),
            };
            let inner = parse_entity(
                &raw,
                ContentType::text_plain_us_ascii(),
                depth + 1,
                count,
                limits,
                Some(&raw),
                false,
            );
            PartBody::Embedded {
                raw,
                message: Box::new(inner.into_message()),
            }
        }
    } else {
        PartBody::Leaf(decoded.into_owned())
    };
    MimePart {
        defects,
        decoded_len,
        original_content_type,
        headers,
        content_type,
        encoding,
        disposition,
        filename,
        content_id,
        description,
        body,
    }
}

/// Frames a multipart body on the first reading that opens a part: the
/// literal boundary under RFC 2046 delimiters (the reading the wire scan and
/// every conforming receiver use), then the decoded encoded-word spelling
/// under RFC 2046 delimiters, then each spelling under lenient delimiters
/// (`--b-`, trailing junk whitespace). The lenient readings run only when no
/// spelling opens a part conformingly, so a malformed preamble line such as
/// `--b-` or `--b---` can never open or close the multipart ahead of real
/// framing; they exist because a mail user shown a broken sender's message
/// expects its content, not an empty body. When nothing opens a part, the
/// lenient literal reading stands, keeping its close flag (`--b--` alone is
/// an empty, closed multipart, not a truncated one).
fn split_multipart<'a>(
    body: &'a [u8],
    spellings: &[String],
    remaining: usize,
) -> (Vec<&'a [u8]>, bool) {
    let readings = [Delimiters::Strict, Delimiters::Lenient]
        .into_iter()
        .flat_map(|delimiters| spellings.iter().map(move |spelling| (spelling, delimiters)));
    let mut fallback = None;
    let mut chosen = None;
    for (spelling, delimiters) in readings {
        let split = split_segments(body, spelling.as_bytes(), delimiters, Some(remaining));
        if !split.0.is_empty() {
            chosen = Some(split);
            break;
        }
        if fallback.is_none() && matches!(delimiters, Delimiters::Lenient) {
            fallback = Some(split);
        }
    }
    chosen.or(fallback).unwrap_or_default()
}

/// The parts of a multipart body that is not transfer encoded, as
/// [`parse_entity`] frames them: each is a slice of `body` that ends where the
/// next delimiter line starts, its line break included. An editor cuts at the
/// same places the parser read, so the two cannot disagree.
pub(crate) fn multipart_segments<'a>(body: &'a [u8], content_type: &ContentType) -> Vec<&'a [u8]> {
    split_multipart(body, &content_type.boundary_spellings(), usize::MAX).0
}

#[cfg(test)]
#[path = "parse_tests.rs"]
mod tests;
