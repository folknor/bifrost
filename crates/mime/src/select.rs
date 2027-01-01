use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use bifrost_types::BodyPart;
use bytes::Bytes;

use super::body::{BodySection, needs_line_break};
use super::cid;
use super::excerpt::html_text;
use super::limits::{Defect, MimeLimits};
use super::parse::{MimePart, ParsedMessage, PartBody};

/// A message as a reader shows it.
#[derive(Debug, Clone, Default)]
pub struct DecodedBody {
    /// The whole message as plain text, or `None` when a part of it has no
    /// plain version.
    pub text: Option<String>,
    /// The whole message for an HTML reader, or `None` when nothing in it is
    /// HTML. Each part is a document of its own, see
    /// [`bifrost_types::Message::body_html`].
    pub html: Option<Vec<BodyPart>>,
    pub attachments: Vec<DecodedAttachment>,
    /// Defects of the text shown, from its charset or its limit.
    pub defects: Vec<Defect>,
    /// Some of the message may be missing or wrong: the text is cut or cannot
    /// be read for certain, a file is `damaged`, or the parser may have missed a
    /// part. A forwarded message that is damaged inside is still a whole file,
    /// so that does not count.
    pub incomplete: bool,
}

/// A message as an editor needs it, to write it back.
#[derive(Debug, Clone, Default)]
pub struct DecodedSections {
    pub sections: Vec<BodySection>,
    pub attachments: Vec<DecodedAttachment>,
    /// Empty if the parser and the decoder read all of these without a guess.
    /// Otherwise, writing them back can lose something the sender wrote.
    pub defects: Vec<Defect>,
}

#[derive(Debug, Clone)]
pub struct DecodedAttachment {
    pub filename: Option<String>,
    pub content_type: String,
    pub content_id: Option<String>,
    /// The sender says so, or leaves it open and the HTML shows the part.
    pub inline: bool,
    /// `None` if the provider of a [`PartBody::External`] does not say.
    pub size: Option<u64>,
    pub content: AttachmentContent,
    /// The bytes may not be those of the file the sender attached: the end may
    /// be missing, or the transfer encoding is damaged or unclear.
    pub damaged: bool,
}

/// Where the bytes of a listed part are.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AttachmentContent {
    Bytes(Bytes),
    /// In the message, and left out because
    /// [`SelectOptions::include_attachment_bytes`] is off.
    Omitted,
    /// The id of a [`PartBody::External`].
    External(String),
}

#[derive(Debug, Clone, Copy)]
pub struct SelectOptions {
    pub include_attachment_bytes: bool,
    /// Bounds the plain text and the HTML each as a whole.
    pub max_body_bytes: Option<usize>,
    /// `max_text_bytes` bounds the same two as `max_body_bytes`.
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

/// One version of some content: the text parts to show in order, and the other
/// parts that go where it goes, such as the images of an HTML version.
#[derive(Clone, Default)]
struct Version<'a> {
    parts: Vec<&'a MimePart>,
    owned: Vec<&'a MimePart>,
}

impl<'a> Version<'a> {
    fn extend(&mut self, other: &Self) {
        self.parts.extend(&other.parts);
        self.owned.extend(&other.owned);
    }

    fn is_lossy(&self, damaged: &PartIds) -> bool {
        self.parts.iter().any(|part| is_lost(part, damaged))
    }

    /// Whether a reader gets something from it, and all of it. A part that is not
    /// loaded yet counts, since asking again after the load settles it.
    fn is_usable(&self, damaged: &PartIds) -> bool {
        !self.is_lossy(damaged) && self.parts.iter().any(|part| !is_blank(part))
    }
}

type PartIds = HashSet<*const MimePart>;

fn is_blank(part: &MimePart) -> bool {
    // The NUL is the other half of white space in UTF-16.
    let white = |byte: &u8| byte.is_ascii_whitespace() || *byte == 0;
    match &part.body {
        PartBody::Leaf(bytes) => bytes.iter().all(white),
        PartBody::Unavailable => true,
        _ => false,
    }
}

/// Whether nothing is left of a text. A blank one that is not damaged is what
/// the sender wrote. One that is damaged and still says something is shown with
/// a warning, since a stray character in the base64 of a long HTML mail, or a cut
/// at its end, is no reason to show the plain text instead.
fn is_lost(part: &MimePart, damaged: &PartIds) -> bool {
    matches!(part.body, PartBody::Unavailable)
        || (is_blank(part) && damaged.contains(&std::ptr::from_ref(part)))
}

/// One form of a multipart/alternative, while its children are read in order.
#[derive(Default)]
struct Form<'a> {
    newest: Option<Version<'a>>,
    /// The last usable version before the newest.
    older: Option<Version<'a>>,
    /// See [`Content::lost`].
    lost: Option<Version<'a>>,
}

impl<'a> Form<'a> {
    /// `lost` is what the child itself had to pass over.
    fn add(&mut self, version: Option<Version<'a>>, lost: Option<Version<'a>>, damaged: &PartIds) {
        if let Some(version) = version {
            self.lost = version.is_lossy(damaged).then(|| version.clone());
            if let Some(before) = self.newest.replace(version)
                && before.is_usable(damaged)
            {
                self.older = Some(before);
            }
        }
        extend_version(&mut self.lost, lost);
    }

    /// The version to show if a lossy one may not be.
    fn readable(&self, damaged: &PartIds) -> Option<&Version<'a>> {
        self.newest
            .as_ref()
            .filter(|version| !version.is_lossy(damaged))
            .or(self.older.as_ref())
    }
}

fn extend_version<'a>(version: &mut Option<Version<'a>>, more: Option<Version<'a>>) {
    match version {
        Some(version) => version.extend(&more.unwrap_or_default()),
        None => *version = more,
    }
}

/// One stretch of the message, in the versions the sender supplied.
#[derive(Default)]
struct Section<'a> {
    text: Option<Version<'a>>,
    html: Option<Version<'a>>,
}

/// What a part of the MIME tree contributes to the message.
#[derive(Default)]
struct Content<'a> {
    sections: Vec<Section<'a>>,
    /// Files the sender attached. They stay wherever a sender put them.
    files: Vec<&'a MimePart>,
    /// Parts that are neither text to show nor a file. They stay as long as
    /// some version of the content beside them does.
    loose: Vec<&'a MimePart>,
    /// By form, the lost versions that no later version replaced. Another one is
    /// shown in their place. The user still has to learn of the loss, an editor
    /// must not write the rest back as if it were all, and the images are still
    /// there to open.
    lost: Section<'a>,
}

impl<'a> Content<'a> {
    fn append(&mut self, mut other: Self) {
        extend_version(&mut self.lost.text, other.lost.text);
        extend_version(&mut self.lost.html, other.lost.html);
        self.sections.append(&mut other.sections);
        self.files.append(&mut other.files);
        self.loose.append(&mut other.loose);
    }

    /// All of it as plain text. A partial text would pass for the whole
    /// message, and a reader could not tell that something is missing.
    fn text(&self) -> Option<Version<'a>> {
        if self.sections.is_empty() {
            return None;
        }
        let mut whole = Version::default();
        for section in &self.sections {
            whole.extend(section.text.as_ref()?);
        }
        whole.owned.extend(&self.loose);
        Some(whole)
    }

    /// All of it for an HTML reader, who can read plain text too. A section
    /// taken as plain text keeps what that version owns.
    fn html(&self) -> Option<Version<'a>> {
        if self.sections.iter().all(|section| section.html.is_none()) {
            return None;
        }
        let mut whole = Version::default();
        for section in &self.sections {
            if let Some(version) = section.html.as_ref().or(section.text.as_ref()) {
                whole.extend(version);
            }
        }
        whole.owned.extend(&self.loose);
        Some(whole)
    }

    /// Everything to list beside the body, each occurrence once, in the order
    /// of the message. A plain version that is not shown, because another
    /// section has none, still counts: an editor keeps it.
    fn attachments(&self, root: &'a MimePart) -> Vec<&'a MimePart> {
        let versions = self
            .sections
            .iter()
            .chain([&self.lost])
            .flat_map(|section| section.text.iter().chain(&section.html))
            .flat_map(|version| &version.owned);
        let listed: HashSet<*const MimePart> = versions
            .chain(&self.files)
            .chain(&self.loose)
            .map(|part| std::ptr::from_ref::<MimePart>(part))
            .collect();
        let mut ordered = Vec::with_capacity(listed.len());
        in_message_order(root, &listed, &mut ordered);
        ordered
    }
}

fn in_message_order<'a>(
    part: &'a MimePart,
    listed: &HashSet<*const MimePart>,
    ordered: &mut Vec<&'a MimePart>,
) {
    if listed.contains(&std::ptr::from_ref(part)) {
        ordered.push(part);
    }
    if let PartBody::Multipart(children) = &part.body {
        for child in children {
            in_message_order(child, listed, ordered);
        }
    }
}

/// The parts whose bytes may not be what the sender put there.
fn damaged_parts(root: &MimePart) -> PartIds {
    let mut damaged = HashSet::new();
    // The parser records the input limit on the root. Below a multipart, the
    // missing delimiter shows which part the limit cut.
    let cut = root.defects.contains(&Defect::Truncated);
    collect_damaged(root, cut, false, &mut damaged);
    damaged
}

/// `cut` says that no delimiter ends the part. `doubt` says that a multipart
/// around it is in doubt: its bytes are the ones this part was read from.
fn collect_damaged(part: &MimePart, cut: bool, doubt: bool, damaged: &mut PartIds) {
    let doubt = doubt || in_doubt(part);
    if cut || doubt {
        damaged.insert(std::ptr::from_ref(part));
    }
    if let PartBody::Multipart(children) = &part.body {
        // A delimiter ends every child but the last. With too many parts it ends
        // the last one too, since a part that is left out follows. A child that
        // is a closed multipart has ended its own parts, so `cut` stops here.
        let open = part.defects.contains(&Defect::UnclosedMultipart)
            && !part.defects.contains(&Defect::PartCountExceeded);
        for (index, child) in children.iter().enumerate() {
            let cut = open && index + 1 == children.len();
            collect_damaged(child, cut, doubt, damaged);
        }
    }
}

/// The external parts that [`select_body_with`] needs as text, in the order of
/// the message. Replace the body of each with its bytes, or with
/// [`PartBody::Unavailable`] if they cannot be had. An older version can take
/// over then, with external parts of its own, so ask again until none are left.
/// Ask after each part to load none that a loss has made useless.
pub fn missing_body_mut(message: &mut ParsedMessage) -> Vec<&mut MimePart> {
    let damaged = damaged_parts(&message.root);
    let content = root_content(message, &damaged);
    let missing = external([content.text(), content.html()].iter().flatten());
    parts_mut(&mut message.root, &missing)
}

/// The same for [`select_sections`], which needs every version it keeps.
pub fn missing_sections_mut(message: &mut ParsedMessage) -> Vec<&mut MimePart> {
    let damaged = damaged_parts(&message.root);
    let content = root_content(message, &damaged);
    let versions = content
        .sections
        .iter()
        .flat_map(|section| section.text.iter().chain(&section.html));
    let missing = external(versions);
    parts_mut(&mut message.root, &missing)
}

fn external<'a>(versions: impl Iterator<Item = &'a Version<'a>>) -> HashSet<*const MimePart> {
    versions
        .flat_map(|version| version.parts.iter().copied())
        .filter(|part| is_external(part))
        .map(std::ptr::from_ref)
        .collect()
}

fn is_external(part: &MimePart) -> bool {
    matches!(part.body, PartBody::External { .. })
}

fn parts_mut<'a>(
    root: &'a mut MimePart,
    wanted: &HashSet<*const MimePart>,
) -> Vec<&'a mut MimePart> {
    if wanted.contains(&std::ptr::from_ref(root)) {
        return vec![root];
    }
    match &mut root.body {
        PartBody::Multipart(children) => children
            .iter_mut()
            .flat_map(|child| parts_mut(child, wanted))
            .collect(),
        _ => Vec::new(),
    }
}

pub fn select_body(message: &ParsedMessage) -> DecodedBody {
    select_body_with(message, SelectOptions::default())
}

pub fn select_body_with(message: &ParsedMessage, options: SelectOptions) -> DecodedBody {
    let damaged = damaged_parts(&message.root);
    let content = root_content(message, &damaged);
    let mut decoder = Decoder::new(&options.limits);
    let mut limit = options.limits.max_text_bytes;
    if let Some(max) = options.max_body_bytes {
        limit = limit.min(max);
    }
    // The two forms have a budget each, so that a long text cannot cut the
    // HTML. A part that neither form shows is never decoded.
    let (text, html) = (content.text(), content.html());
    let damaged_text = [&text, &html, &content.lost.text, &content.lost.html]
        .into_iter()
        .flatten()
        .flat_map(|version| &version.parts)
        .any(|part| damaged.contains(&std::ptr::from_ref::<MimePart>(part)));
    let text = text.and_then(|version| decoder.joined(&version.parts, limit));
    let html = html.and_then(|version| decoder.documents(&version.parts, limit));
    for version in [&content.lost.text, &content.lost.html]
        .into_iter()
        .flatten()
    {
        decoder.available(&version.parts);
    }
    let attachments = attachments(
        message,
        &content,
        &damaged,
        html.as_deref().unwrap_or_default(),
        options.include_attachment_bytes,
    );
    // An unknown charset counts too: the text shows, perhaps in the wrong
    // characters. A JMAP server reports that the same way (RFC 8621 section
    // 4.1.4), and a user expects the same warning in every account.
    let incomplete = may_miss_parts(&message.root)
        || damaged_text
        || attachments.iter().any(|file| file.damaged)
        || !decoder.defects.is_empty();
    DecodedBody {
        text,
        html,
        attachments,
        incomplete,
        defects: decoder.defects,
    }
}

/// The start of the message as text, at most `limit` bytes, for a list of
/// messages. `None` if the message has no text and no HTML.
///
/// Each section counts as its plain version. Where that is missing or blank, as
/// in much advertising, it is the text of the HTML: an Outlook user expects
/// every mail in the list to show how it begins. A part of the message is fine
/// here, since nobody takes an excerpt for all of it.
pub fn select_excerpt(message: &ParsedMessage, limit: usize) -> Option<String> {
    let content = root_content(message, &damaged_parts(&message.root));
    if content.sections.is_empty() {
        return None;
    }
    let mut decoder = Decoder::new(&MimeLimits::default());
    let mut excerpt = String::new();
    // Returns whether the excerpt is full. Once something did not fit, nothing
    // behind it may follow: that would read as if nothing were between them.
    let mut add = |text: &str| {
        let line_break = usize::from(needs_line_break(&excerpt));
        let Some(room) = limit.checked_sub(excerpt.len() + line_break) else {
            return true;
        };
        let kept = prefix(text, room);
        if !kept.is_empty() {
            excerpt.push_str(&"\n"[..line_break]);
            excerpt.push_str(kept);
        }
        kept.len() < text.len()
    };
    for section in &content.sections {
        let plain = section
            .text
            .as_ref()
            .and_then(|version| decoder.joined(&version.parts, usize::MAX))
            .filter(|text| !text.trim().is_empty());
        let full = match (plain, &section.html) {
            (Some(text), _) => add(&text),
            (None, Some(version)) => decoder
                .documents(&version.parts, usize::MAX)
                .unwrap_or_default()
                .iter()
                .any(|part| match part {
                    BodyPart::Html(html) => add(&html_text(html, limit)),
                    BodyPart::Plain(text) => add(text),
                    _ => false,
                }),
            (None, None) => false,
        };
        if full {
            break;
        }
    }
    Some(excerpt)
}

/// The same selection for an editor that writes the message back. It keeps
/// every version of every section, and cuts no text to a display limit.
pub fn select_sections(message: &ParsedMessage) -> DecodedSections {
    let damaged = damaged_parts(&message.root);
    let content = root_content(message, &damaged);
    let (sections, mut defects) = decode_sections(&content);
    let html: Vec<BodyPart> = sections
        .iter()
        .filter_map(|section| section.html.clone())
        .flatten()
        .collect();
    let attachments = attachments(message, &content, &damaged, &html, true);
    let mut kept = text_parts(&content);
    kept.extend(
        content
            .attachments(&message.root)
            .into_iter()
            .map(std::ptr::from_ref),
    );
    parser_defects(&message.root, true, &kept, &mut defects);
    DecodedSections {
        sections,
        attachments,
        defects,
    }
}

/// The sections of [`select_sections`], with the defects that concern them and
/// not the files.
pub(crate) fn read_sections(message: &ParsedMessage) -> (Vec<BodySection>, Vec<Defect>) {
    let content = root_content(message, &damaged_parts(&message.root));
    let (sections, mut defects) = decode_sections(&content);
    let root = !listed_parts(message)
        .iter()
        .any(|part| std::ptr::eq(*part, &message.root));
    parser_defects(&message.root, root, &text_parts(&content), &mut defects);
    (sections, defects)
}

fn decode_sections(content: &Content<'_>) -> (Vec<BodySection>, Vec<Defect>) {
    let mut decoder = Decoder::new(&MimeLimits::default());
    let mut sections = Vec::with_capacity(content.sections.len());
    for section in &content.sections {
        sections.push(BodySection {
            text: section
                .text
                .as_ref()
                .and_then(|version| decoder.joined(&version.parts, usize::MAX)),
            html: section
                .html
                .as_ref()
                .and_then(|version| decoder.documents(&version.parts, usize::MAX)),
        });
    }
    (sections, decoder.defects)
}

/// The parts that some version of some section shows, or would show if they were
/// not lost.
fn text_parts(content: &Content<'_>) -> PartIds {
    content
        .sections
        .iter()
        .chain([&content.lost])
        .flat_map(|section| section.text.iter().chain(&section.html))
        .flat_map(|version| version.parts.iter().copied())
        .map(std::ptr::from_ref::<MimePart>)
        .collect()
}

/// Decodes each selected part once, however many forms of the body show it.
struct Decoder {
    limits: MimeLimits,
    decoded: HashMap<*const MimePart, Rc<str>>,
    defects: Vec<Defect>,
}

impl Decoder {
    fn new(limits: &MimeLimits) -> Self {
        Self {
            limits: MimeLimits {
                max_text_bytes: usize::MAX,
                ..*limits
            },
            decoded: HashMap::new(),
            defects: Vec::new(),
        }
    }

    fn text(&mut self, part: &MimePart) -> Rc<str> {
        let text = self
            .decoded
            .entry(std::ptr::from_ref(part))
            .or_insert_with(|| {
                part.text_with(&self.limits, &mut self.defects)
                    .unwrap_or_default()
                    .into()
            });
        Rc::clone(text)
    }

    fn report_missing(&mut self) {
        if !self.defects.contains(&Defect::MissingBody) {
            self.defects.push(Defect::MissingBody);
        }
    }

    /// `None` if a part is not loaded: the rest would pass for the whole. Of a
    /// part that cannot be had, no more will come, so the user reads the rest.
    fn joined(&mut self, parts: &[&MimePart], limit: usize) -> Option<String> {
        if parts.iter().any(|part| is_external(part)) {
            self.report_missing();
            return None;
        }
        let mut whole = String::new();
        let available = self.available(parts);
        if available.is_empty() {
            return None;
        }
        for (index, part) in available.iter().enumerate() {
            let text = self.text(part);
            if index > 0 && needs_line_break(&whole) {
                if whole.len() == limit {
                    self.defects.push(Defect::TextTruncated);
                    break;
                }
                whole.push('\n');
            }
            let kept = prefix(&text, limit - whole.len());
            let cut = kept.len() < text.len();
            whole.push_str(kept);
            if cut {
                self.defects.push(Defect::TextTruncated);
                break;
            }
        }
        Some(whole)
    }

    /// The parts whose bytes can be had. Reports the others.
    fn available<'a>(&mut self, parts: &[&'a MimePart]) -> Vec<&'a MimePart> {
        let mut available = parts.to_vec();
        available.retain(|part| !matches!(part.body, PartBody::Unavailable));
        if available.len() < parts.len() {
            self.report_missing();
        }
        available
    }

    /// Leaves out a part that is not loaded. `None` if nothing is left.
    fn documents(&mut self, parts: &[&MimePart], limit: usize) -> Option<Vec<BodyPart>> {
        let mut documents = Vec::with_capacity(parts.len());
        let mut left = limit;
        for part in self.available(parts) {
            if is_external(part) {
                self.report_missing();
                continue;
            }
            let text = self.text(part);
            let kept = prefix(&text, left);
            let cut = kept.len() < text.len();
            left -= kept.len();
            if !(cut && kept.is_empty()) {
                documents.push(if part.content_type.subtype == "html" {
                    BodyPart::Html(kept.to_owned())
                } else {
                    BodyPart::Plain(kept.to_owned())
                });
            }
            if cut {
                self.defects.push(Defect::TextTruncated);
                break;
            }
        }
        (!documents.is_empty()).then_some(documents)
    }
}

fn prefix(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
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

/// Whether the bytes of this part may be wrong, apart from a missing end. The
/// same goes for everything that was read from them.
///
/// Malformed quoted-printable is left out. The decoder keeps such an escape as
/// it is written, and the usual cause is a footer with a bare `=` in a URL that
/// a mailing list added to healthy text. A warning on all of those would teach
/// the user to ignore it. Base64 is different: a character that is skipped is
/// gone, and it shifts the ones after it.
fn in_doubt(part: &MimePart) -> bool {
    let has = |defect| part.defects.contains(&defect);
    // With no blank line after the header, a line that is no field is the start
    // of the content. One that reads as a field cannot be told from a header,
    // and a part of fields alone is legal and empty (RFC 2046 section 5.1.1).
    let content_in_header = has(Defect::MissingHeaderSeparator) && has(Defect::MalformedHeaderLine);
    content_in_header
        || part.defects.iter().any(|defect| {
            matches!(
                defect,
                Defect::HeaderBlockTooLarge
                    | Defect::ConflictingTransferEncoding
                    | Defect::FoldedTransferEncoding
                    | Defect::UnknownTransferEncoding
                    | Defect::MalformedBase64
            )
        })
}

fn is_container(part: &MimePart) -> bool {
    // An unknown transfer encoding replaces the type of a multipart too.
    part.declared_content_type().ty == "multipart"
}

/// A multipart that was not taken apart, such as one without a usable boundary. It can
/// hold a file, so it is listed as one itself, whichever version is shown.
fn is_unread_container(part: &MimePart) -> bool {
    let has_content = match &part.body {
        PartBody::Multipart(_) | PartBody::Unavailable => return false,
        PartBody::Leaf(bytes) => !bytes.is_empty(),
        PartBody::Embedded { .. } | PartBody::External { .. } => true,
    };
    is_container(part) && (has_content || in_doubt(part))
}

/// Whether this entity or something inside it can have had parts that were not
/// found. That matters even in a version that is not shown, since a file stays
/// wherever a sender put it. Forwarded messages are files of their own.
fn may_miss_parts(part: &MimePart) -> bool {
    part.defects.iter().any(is_truncation)
        || matches!(part.body, PartBody::Unavailable)
        || is_unread_container(part)
        || (is_container(part) && in_doubt(part))
        || matches!(&part.body, PartBody::Multipart(children)
            if children.iter().any(may_miss_parts))
}

/// What the parser had to guess or cut to read the parts in `kept`. A multipart
/// is decoded before its children are, so its defects are theirs too. A part
/// that is gone with its version matters only if something was cut there: that
/// can be a file, and files stay. A forwarded message keeps its bytes, so
/// nothing inside it counts. Returns whether anything kept is in `part`.
fn parser_defects(part: &MimePart, root: bool, kept: &PartIds, defects: &mut Vec<Defect>) -> bool {
    let mut keeps = kept.contains(&std::ptr::from_ref(part));
    if let PartBody::Multipart(children) = &part.body {
        for child in children {
            keeps |= parser_defects(child, false, kept, defects);
        }
    }
    let counts = |defect: &&Defect| root || keeps || is_truncation(defect);
    defects.extend(part.defects.iter().filter(counts).cloned());
    if keeps
        && matches!(part.body, PartBody::Unavailable)
        && !defects.contains(&Defect::MissingBody)
    {
        defects.push(Defect::MissingBody);
    }
    keeps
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

fn root_content<'a>(message: &'a ParsedMessage, damaged: &PartIds) -> Content<'a> {
    // The disposition of a root multipart describes the message itself. Hiding
    // the whole text of a mail behind it would show the user a blank one.
    content(&message.root, true, damaged)
}

fn content<'a>(part: &'a MimePart, root: bool, damaged: &PartIds) -> Content<'a> {
    let mut found = Content::default();
    let children = match &part.body {
        PartBody::Multipart(children) => children,
        PartBody::Leaf(_) | PartBody::External { .. } | PartBody::Unavailable
            if !attached(part) && part.content_type.ty == "text" =>
        {
            let version = Some(Version {
                parts: vec![part],
                owned: Vec::new(),
            });
            match part.content_type.subtype.as_str() {
                "plain" => found.sections.push(Section {
                    text: version,
                    html: None,
                }),
                "html" => found.sections.push(Section {
                    text: None,
                    html: version,
                }),
                _ => without_body(part, false, &mut found),
            }
            return found;
        }
        PartBody::Leaf(_)
        | PartBody::Embedded { .. }
        | PartBody::External { .. }
        | PartBody::Unavailable => {
            without_body(part, false, &mut found);
            return found;
        }
    };
    if !root && attached(part) {
        without_body(part, true, &mut found);
        return found;
    }
    match part.content_type.subtype.as_str() {
        // RFC 1847 section 2.2 gives multipart/encrypted a control part
        // and ciphertext. Neither can supply a preview.
        "encrypted" => without_body(part, false, &mut found),
        "alternative" => {
            // RFC 2046 section 5.1.4 prefers the last supported version. The
            // older ones go, with everything that is theirs alone. They all say
            // the same, so an older one that is whole stands in for one with a
            // lost part. An Outlook user expects to read the mail and to be
            // warned, not a blank page or a footer with the message missing.
            let (mut text, mut html) = (Form::default(), Form::default());
            let mut loose = Vec::new();
            for child in children {
                let mut version = content(child, false, damaged);
                found.files.append(&mut version.files);
                if version.sections.is_empty() {
                    loose.append(&mut version.loose);
                    continue;
                }
                text.add(version.text(), version.lost.text.take(), damaged);
                html.add(version.html(), version.lost.html.take(), damaged);
            }
            let readable = [text.readable(damaged), html.readable(damaged)];
            // With nothing better to show, the newest versions stay, and what is
            // left of them.
            let chosen = if readable.iter().flatten().any(|it| it.is_usable(damaged)) {
                let [text, html] = readable.map(Option::<&Version<'_>>::cloned);
                Section { text, html }
            } else {
                Section {
                    text: text.newest,
                    html: html.newest,
                }
            };
            found.lost = Section {
                text: text.lost,
                html: html.lost,
            };
            if chosen.text.is_some() || chosen.html.is_some() {
                found.sections.push(chosen);
            } else {
                // Nothing to show instead of these, so the user gets to see
                // that they are there.
                found.loose = loose;
            }
        }
        "related" => {
            let main = related_root(part, children);
            let mut resources = Content::default();
            for (index, child) in children.iter().enumerate() {
                if index == main {
                    found = content(child, false, damaged);
                } else {
                    // The text of a resource is not the message, even in a
                    // multipart/alternative of its own.
                    without_body(child, false, &mut resources);
                }
            }
            found.files.append(&mut resources.files);
            give_resources(&mut found, resources.loose);
        }
        "signed" => {
            for (index, child) in children.iter().enumerate() {
                if index == 0 {
                    found = content(child, false, damaged);
                } else {
                    without_body(child, false, &mut found);
                }
            }
        }
        // The children of a multipart/mixed follow each other. A mail gateway
        // puts its notice before the original message this way, and mailing
        // lists put a footer after it. An Outlook user expects to read both,
        // one below the other, and not to open an attachment for the message
        // or to miss the warning above it.
        _ => {
            for child in children {
                found.append(content(child, false, damaged));
            }
        }
    }
    found
}

/// Which child of a multipart/related is its root (RFC 2387 section 3.2).
pub(crate) fn related_root(part: &MimePart, children: &[MimePart]) -> usize {
    part.content_type
        .param("start")
        .map(|value| value.trim_matches(['<', '>']))
        .and_then(|id| {
            children
                .iter()
                .position(|child| child.content_id.as_deref() == Some(id))
        })
        .unwrap_or(0)
}

/// The parts behind `attachments` of [`select_sections`], in the same order.
pub(crate) fn listed_parts(message: &ParsedMessage) -> Vec<&MimePart> {
    root_content(message, &damaged_parts(&message.root)).attachments(&message.root)
}

/// The resources of a multipart/related belong to the HTML that shows them, also
/// if that is lost and its plain text stands in for it. Without HTML they belong
/// to the text, and without a body to nobody. The sections of one root stay or go
/// together, so one of them speaks for all.
fn give_resources<'a>(content: &mut Content<'a>, resources: Vec<&'a MimePart>) {
    let sections = &mut content.sections;
    let owner = match sections.iter().position(|section| section.html.is_some()) {
        Some(index) => sections[index].html.as_mut(),
        None if content.lost.html.is_some() => content.lost.html.as_mut(),
        None => sections
            .first_mut()
            .and_then(|section| section.text.as_mut()),
    };
    match owner {
        Some(version) => version.owned.extend(resources),
        None => content.loose.extend(resources),
    }
}

/// Everything below a part that supplies no body. An Outlook user expects a
/// document somebody attached to be there, wherever a broken sender put it, and
/// does not expect the images of a version of the message they never see.
fn without_body<'a>(part: &'a MimePart, attached: bool, found: &mut Content<'a>) {
    let attached = attached || part.disposition == "attachment";
    if let PartBody::Multipart(children) = &part.body {
        for child in children {
            without_body(child, attached, found);
        }
    } else if matches!(part.body, PartBody::Unavailable) {
        // Only a real empty file may look like one.
    } else if attached
        || is_unread_container(part)
        || (part.disposition.is_empty()
            && part.filename.is_some()
            && part.content_id.is_none()
            // A named text/calendar is one more version of the message.
            && part.content_type.essence() != "text/calendar")
    {
        found.files.push(part);
    } else {
        found.loose.push(part);
    }
}

fn attachments(
    message: &ParsedMessage,
    content: &Content<'_>,
    damaged: &PartIds,
    html: &[BodyPart],
    include_bytes: bool,
) -> Vec<DecodedAttachment> {
    let parts = content.attachments(&message.root);
    // A reference only fills in for an absent disposition. Without such a part
    // there is no need to read the HTML.
    let undecided = |part: &MimePart| part.disposition.is_empty() && part.content_id.is_some();
    let shown = if parts.iter().any(|part| undecided(part)) {
        let known = parts
            .iter()
            .filter_map(|part| part.content_id.as_deref())
            .collect();
        cid::shown(html, &known)
    } else {
        HashSet::new()
    };
    parts
        .into_iter()
        .map(|part| {
            let referenced = || {
                let id = part.content_id.as_deref();
                part.disposition.is_empty() && id.is_some_and(|id| shown.contains(id))
            };
            // A client can hide inline parts, and nothing shows a container.
            let inline =
                !is_unread_container(part) && (part.disposition == "inline" || referenced());
            let damaged = damaged.contains(&std::ptr::from_ref(part));
            attachment(part, inline, include_bytes, damaged)
        })
        .collect()
}

fn attachment(
    part: &MimePart,
    inline: bool,
    include_bytes: bool,
    damaged: bool,
) -> DecodedAttachment {
    let inside = |size: usize, bytes: &dyn Fn() -> Bytes| {
        let content = if include_bytes {
            AttachmentContent::Bytes(bytes())
        } else {
            AttachmentContent::Omitted
        };
        (Some(size as u64), content)
    };
    let (size, content) = match &part.body {
        PartBody::Leaf(bytes) => inside(bytes.len(), &|| Bytes::copy_from_slice(bytes)),
        PartBody::Embedded { raw, .. } => inside(raw.len(), &|| raw.clone()),
        PartBody::External { id, size } => (*size, AttachmentContent::External(id.clone())),
        PartBody::Multipart(_) | PartBody::Unavailable => {
            unreachable!("only leaves with content are listed")
        }
    };
    DecodedAttachment {
        filename: part.filename.clone(),
        content_type: part.content_type.essence(),
        content_id: part.content_id.clone(),
        inline,
        size,
        content,
        damaged,
    }
}

#[cfg(test)]
#[path = "select_tests.rs"]
mod tests;
