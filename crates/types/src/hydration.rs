//! Thread and message hydration shapes.
//!
//! `thread_hydrate` and `message_hydrate` are the typed read-side
//! primitives consumers call when they already know which messages
//! they want and want the parsed shape rather than raw MIME bytes.
//! Distinct from `get_stream` (which is the streaming, projection-
//! driven engine read path) - the hydration primitives are
//! one-shot, request-response, and shaped for a UI consumer.

use std::borrow::Cow;
use std::time::SystemTime;

use bytes::Bytes;

use crate::blob::BlobHandle;
use crate::compose::Address;
use crate::cursor::MembershipScope;
use crate::ids::{ObjectId, ThreadId};

/// Message importance, the uniform representation of the
/// single-valued/exclusive priority bit that Graph (`importance`),
/// JMAP (`$important`-adjacent keywords), and IMAP (no native field)
/// each express differently. Exclusive by construction: a message has
/// exactly one importance at a time, which is the whole point - it is
/// why a consumer must never expand one importance change into two
/// intents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Importance {
    Low,
    Normal,
    High,
}

/// Parsed-message projection selector for `Account::message_hydrate`.
///
/// This always returns a `Message`. `crate::Projection` instead selects
/// flags, inventory metadata or MIME bytes from `Account::get_stream`;
/// sharing a selector would admit requests with no parsed-message meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HydrationProjection {
    /// Headers + memberships only. Cheapest projection.
    Headers,
    /// Headers + the start of the text, in [`Message::body_text`]. No HTML. The
    /// limit is in bytes of UTF-8, and the text never ends inside a character.
    Preview(usize),
    /// All parts decoded, no attachment bytes.
    Full,
    /// `Full` plus inline-attachment bytes.
    FullWithBlobs,
}

/// Where a hydrated attachment's content is available.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum AttachmentSource {
    /// A provider-owned object that can be fetched through `Account::open_blob`.
    Blob(BlobHandle),
    /// Decoded bytes already carried in the hydration response.
    Inline(Bytes),
    /// Metadata only; this provider cannot offer an openable blob.
    None,
}

/// One part of a body as an HTML reader sees it, see [`Message::body_html`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BodyPart {
    /// Text the sender supplied without an HTML version.
    Plain(String),
    /// An HTML document as the sender wrote it, unmodified and untrusted.
    Html(String),
}

impl BodyPart {
    /// This part as an HTML document of its own: HTML as it is, plain text
    /// escaped with its line breaks kept. Joining the results of several
    /// parts into one document lets one part restyle or hide another.
    pub fn to_html(&self) -> Cow<'_, str> {
        match self {
            Self::Html(html) => Cow::Borrowed(html),
            Self::Plain(text) => {
                let mut html = String::with_capacity(text.len() + 48);
                html.push_str("<div style=\"white-space: pre-wrap\">");
                for character in text.chars() {
                    match character {
                        '&' => html.push_str("&amp;"),
                        '<' => html.push_str("&lt;"),
                        '>' => html.push_str("&gt;"),
                        other => html.push(other),
                    }
                }
                html.push_str("</div>");
                Cow::Owned(html)
            }
        }
    }
}

/// The name to show for a file whose sender calls it `stated`, or `None` if
/// nothing usable is left of it.
///
/// The sender chooses the name, and a client joins it to a folder when the user
/// saves the file. So path separators and control characters are removed, and a
/// name that is a path of its own (`.` or `..`) is no name. What only one
/// platform forbids stays, such as the colon of `Re: offer.pdf`: whoever writes
/// the file applies the rules of its file system.
#[must_use]
pub fn attachment_file_name(stated: &str) -> Option<String> {
    let name: String = stated
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '/' | '\\'))
        .collect();
    let name = name.trim();
    (!matches!(name, "" | "." | "..")).then(|| name.to_owned())
}

/// One user-facing inbound message attachment.
#[derive(Debug, Clone)]
pub struct MessageAttachment {
    /// As [`attachment_file_name`] gives it, on every provider.
    pub filename: Option<String>,
    // Preserve the declared wire media type. parse_content_type is a tolerant
    // inbound parser: malformed input becomes text/plain, which would silently
    // change an outbound declaration or hide inbound evidence.
    pub content_type: Option<String>,
    pub content_id: Option<String>,
    pub inline: bool,
    pub size: Option<u64>,
    pub source: AttachmentSource,
    /// The bytes may not be those of the file the sender attached, for example
    /// because its end is missing. Says nothing about the other files of the
    /// message. Only IMAP sets it: the other providers do not report such
    /// damage.
    pub damaged: bool,
}

/// A reference to one stored part occurrence of a draft, for removing it with
/// [`crate::DraftEdit::remove_parts`].
///
/// It names an occurrence, never content: two parts with identical bytes are
/// two references. It is bound to the exact stored version of the draft it
/// was read from (the provider's message id, its part id, and a witness of
/// that part's blob and header fields), so after any save that replaces the
/// draft a fresh read is needed, and a reference that no longer names the
/// same stored part makes the whole edit refuse rather than remove a
/// different one. Valid only with the account that returned it, like the
/// draft handle itself. Opaque to consumers; constructed by protocol crates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentPart {
    message: ObjectId,
    part: String,
    blob: String,
    headers: Vec<(String, String)>,
}

impl AttachmentPart {
    /// For protocol crates: the message the part belongs to, the provider's
    /// part id, and the witness (the part's blob id and its header fields
    /// in order, as the provider reports them).
    pub fn new(
        message: ObjectId,
        part: String,
        blob: String,
        headers: Vec<(String, String)>,
    ) -> Self {
        Self {
            message,
            part,
            blob,
            headers,
        }
    }

    /// The message the part belongs to.
    pub fn message(&self) -> &ObjectId {
        &self.message
    }

    /// Set the message id, for a protocol crate that qualifies hydrated ids
    /// after building the reference.
    pub fn set_message(&mut self, message: ObjectId) {
        self.message = message;
    }

    /// The provider's part id.
    pub fn part(&self) -> &str {
        &self.part
    }

    /// The witnessed blob id.
    pub fn blob(&self) -> &str {
        &self.blob
    }

    /// The witnessed header fields, in order.
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }
}

/// One stored part of a draft that `draft_update` can remove by reference:
/// an attachment or a named inline resource (a Content-ID or
/// Content-Location the HTML may load). Listed separately from
/// [`Message::attachments`], which keeps its reader meaning; every field
/// here describes the same stored part the reference names.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DraftPart {
    pub part: AttachmentPart,
    /// As [`attachment_file_name`] gives it.
    pub filename: Option<String>,
    pub content_type: Option<String>,
    /// Bare Content-ID, no angle brackets.
    pub content_id: Option<String>,
    pub content_location: Option<String>,
    pub size: Option<u64>,
    pub source: AttachmentSource,
}

impl DraftPart {
    /// For protocol crates.
    pub fn new(part: AttachmentPart, source: AttachmentSource) -> Self {
        Self {
            part,
            filename: None,
            content_type: None,
            content_id: None,
            content_location: None,
            size: None,
            source,
        }
    }
}

/// One hydrated message returned by `message_hydrate` or sitting
/// inside a `ThreadHydration`.
///
/// `mutation::HydratedObject` carries flags, inventory metadata or MIME
/// bytes for bulk reads. `Message` carries parsed content. Both use the
/// inventory membership vocabulary so opening a message preserves its
/// folder/label identity and shared ownership in the user's mailbox view.
///
/// Not `#[non_exhaustive]` because protocol Account impls construct
/// `Message` directly.
#[derive(Debug, Clone)]
pub struct Message {
    pub id: ObjectId,
    pub thread_id: Option<ThreadId>,
    pub from: Vec<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub reply_to: Vec<Address>,
    pub subject: Option<String>,
    pub date: Option<SystemTime>,
    /// Placement and ownership, in the same vocabulary and namespace as
    /// `crate::InventoryEntry::memberships`.
    pub memberships: Vec<MembershipScope>,
    /// Keywords / flags currently set on the message.
    pub flags: crate::FlagSet,
    /// Message importance. The uniform, exclusive importance bit:
    /// Graph maps its `low|normal|high` wire field; JMAP/IMAP map the
    /// `$important` keyword (present -> `High`, absent -> `Normal`);
    /// Gmail has no importance field and is always `Normal`.
    pub importance: Importance,
    /// The whole message as plain text. `None` when not requested, and when
    /// some of the message exists only as HTML: a user who reads plain text
    /// must not get a part of the message that looks like all of it. Take
    /// the text from `body_html` then, as for any HTML-only mail.
    ///
    /// [`HydrationProjection::Preview`] puts an excerpt here instead, which can
    /// be the text of the HTML.
    pub body_text: Option<String>,
    /// The whole message for an HTML reader, in reading order. `None` when
    /// not requested, and when nothing in the message is HTML.
    ///
    /// Show the parts one below the other, each as a document of its own. A
    /// mail gateway's notice and the message below it have different authors,
    /// and in one joined document a style of the sender could hide the notice.
    ///
    /// When `incomplete` is set the list may end early, even before its first
    /// HTML part.
    pub body_html: Option<Vec<BodyPart>>,
    /// Decoded attachment metadata and, where available, content source.
    pub attachments: Vec<MessageAttachment>,
    /// The stored parts of a draft that `draft_update` can remove by
    /// reference. Empty when the message is not a draft, the projection
    /// carries no body, the provider has no part-level removal (only JMAP
    /// has one), or the draft's structure is not one its editor can change:
    /// empty means no removable occurrence was established.
    pub draft_parts: Vec<DraftPart>,
    /// Total size in bytes when the protocol exposes it.
    pub size_bytes: Option<u64>,
    /// In-Reply-To header value.
    pub in_reply_to: Option<String>,
    /// References header values.
    pub references: Vec<String>,
    /// Some of the message may be missing or wrong, so warn the user before
    /// they rely on it. Set for text that is cut or cannot be read for certain,
    /// a file or an address that is lost, and a file that is
    /// [`damaged`](MessageAttachment::damaged).
    ///
    /// Says nothing about the excerpt of [`HydrationProjection::Preview`]. The
    /// caller asked for a part of the text, and most providers do not tell
    /// whether an excerpt is all of it.
    pub incomplete: bool,
}

/// Full thread hydration result. Lists every message in the thread
/// in delivery order plus the thread-level identifier the consumer
/// can pass back to `move_thread` / `delete_thread`.
///
/// Not `#[non_exhaustive]` because protocol Account impls construct
/// `ThreadHydration` directly.
#[derive(Debug, Clone)]
pub struct ThreadHydration {
    pub id: ThreadId,
    pub messages: Vec<Message>,
}

#[cfg(test)]
mod tests {
    use super::attachment_file_name;

    #[test]
    fn a_file_name_is_one_component_of_a_path() {
        for (stated, shown) in [
            ("../../etc/passwd", Some("....etcpasswd")),
            ("a\\b\r\n\u{7f}.pdf ", Some("ab.pdf")),
            ("Re: offer.pdf", Some("Re: offer.pdf")),
            ("../", None),
            ("./", None),
            ("\u{0} /", None),
        ] {
            assert_eq!(attachment_file_name(stated).as_deref(), shown, "{stated:?}");
        }
    }
}
